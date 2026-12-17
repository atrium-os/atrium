//! aura-ctl: what atrium-net does for Wi-Fi (docs/spec/wifi.md §3.5), as a
//! command, until atrium-net exists. Talks to aura-mlme and aura-keys over
//! their sockets (as root, the `--ctl-uid` both daemons accept).
//!
//!   aura-ctl scan
//!   aura-ctl remember SSID        (passphrase on stdin; stored in Arca)
//!   aura-ctl forget SSID
//!   aura-ctl remember-eap SSID --method peap|ttls-pap|ttls-mschapv2|tls
//!                --identity NAME [--anonymous NAME] [--domain DOMAIN]
//!                [--ca FILE.der | --roots system]   (password on stdin; an 802.1X network)
//!                [--key ID --cert FILE.der]   (EAP-TLS: the key from eap-key)
//!   aura-ctl eap-key SSID --cn NAME --out FILE.der
//!                (EAP-TLS: a key made in Arca; its certificate request)
//!   aura-ctl eap-seen SSID   (the certificate a first join stopped at)
//!   aura-ctl eap-trust SSID  (pin it: "Trust this server")
//!   aura-ctl join SSID [--open | --wpa3 | --eap] [--mac network|random|device]
//!                [--wait SECS] [--dhcp IFACE]
//!   aura-ctl watch SECS     (print aura-mlme's events)
//!   aura-ctl country CC     (regulatory domain, ISO 3166 alpha-2; 00 = world)
//!   aura-ctl leave | status
//!
//! Global: --mlme PATH (/atrium/sockets/aura/mlme.sock), --keys PATH
//! (/atrium/sockets/aura-keys/keys.sock). Exit status 0 on success.

use aura_ipc::{Got, Line, Reader};
use std::io::{BufRead, Write};
use std::os::unix::net::UnixStream;
use std::process::{exit, Command};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

fn die(s: &str) -> ! {
    eprintln!("aura-ctl: {s}");
    exit(1)
}

struct Peer {
    s: UnixStream,
    r: Reader,
}

impl Peer {
    fn connect(path: &str) -> Peer {
        let s = UnixStream::connect(path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
        s.set_read_timeout(Some(Duration::from_millis(500))).ok();
        Peer { s, r: Reader::default() }
    }
    fn send(&mut self, l: &Line) {
        l.send(&mut self.s).unwrap_or_else(|e| die(&format!("send: {e}")));
    }
    /// Next line, waiting until `end`.
    fn next(&mut self, end: Instant) -> Option<Line> {
        loop {
            match self.r.fill(&mut self.s) {
                Ok(v) => {
                    if let Some(Got::Line(l)) = v.into_iter().next() {
                        return Some(l);
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => die("daemon closed the connection"),
            }
            if Instant::now() > end {
                return None;
            }
        }
    }
    fn call(&mut self, l: &Line) -> Line {
        self.send(l);
        self.next(Instant::now() + Duration::from_secs(10)).unwrap_or_else(|| die("no reply"))
    }
}

fn is_printable_ascii_ssid(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    for &c in bytes {
        if !(c.is_ascii_graphic() || c == b' ') {
            return false;
        }
    }
    true
}

fn select_security_mode(open: bool, wpa3: bool, eap: bool) -> &'static str {
    if open {
        "open"
    } else if wpa3 {
        "sae"
    } else if eap {
        "eap"
    } else {
        "psk"
    }
}

fn is_valid_country_code(bytes: &[u8]) -> bool {
    bytes.len() == 2
        && (bytes == b"00" || (bytes[0].is_ascii_uppercase() && bytes[1].is_ascii_uppercase()))
}

fn show(l: &Line) -> String {
    let mut s = l.verb.clone();
    for (k, v) in &l.fields {
        if k == "ssid" {
            let b = aura_ipc::unhex(v).unwrap_or_default();
            if is_printable_ascii_ssid(&b) {
                s.push_str(&format!(" ssid=\"{}\"", String::from_utf8_lossy(&b)));
            } else {
                s.push_str(&format!(" ssid=0x{v}"));
            }
        } else {
            s.push_str(&format!(" {k}={v}"));
        }
    }
    s
}

fn main() {
    let mut mlme = "/atrium/sockets/aura/mlme.sock".to_string();
    let mut keys = "/atrium/sockets/aura-keys/keys.sock".to_string();
    let mut args: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--mlme" => mlme = it.next().unwrap_or_default(),
            "--keys" => keys = it.next().unwrap_or_default(),
            _ => args.push(a),
        }
    }
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let ssid_arg = || args.get(1).map(|s| s.as_bytes().to_vec()).unwrap_or_else(|| die("SSID missing"));
    match cmd {
        "scan" => {
            let mut p = Peer::connect(&mlme);
            p.send(&Line::new("scan"));
            let end = Instant::now() + Duration::from_secs(60);
            while let Some(l) = p.next(end) {
                println!("{}", show(&l));
                if l.verb == "scan-done" || l.verb == "error" {
                    exit(if l.verb == "error" { 1 } else { 0 });
                }
            }
            die("scan timed out");
        }
        "remember" => {
            let ssid = ssid_arg();
            let mut pass = Zeroizing::new(String::new());
            std::io::stdin().lock().read_line(&mut pass).ok();
            let secret = Zeroizing::new(pass.trim_end_matches(['\n', '\r']).as_bytes().to_vec());
            let r = Peer::connect(&keys).call(&Line::new("remember").with_hex("ssid", &ssid).with_hex("secret", &secret));
            println!("{}", show(&r));
            exit((r.verb != "ok") as i32);
        }
        "remember-eap" => {
            let ssid = ssid_arg();
            let mut l = Line::new("remember-eap").with_hex("ssid", &ssid);
            let mut a = args[2..].iter();
            let mut method = String::new();
            while let Some(x) = a.next() {
                let v = a.next().unwrap_or_else(|| die(&format!("{x} needs a value")));
                l = match x.as_str() {
                    "--method" => {
                        method = v.clone();
                        l.with("method", v)
                    }
                    "--identity" => l.with_hex("identity", v.as_bytes()),
                    "--anonymous" => l.with_hex("anonymous", v.as_bytes()),
                    "--domain" => l.with_hex("domain", v.as_bytes()),
                    "--ca" => l.with_hex("ca", &std::fs::read(v).unwrap_or_else(|e| die(&format!("{v}: {e}")))),
                    "--roots" if v == "system" => l.with("roots", "system"),
                    "--key" => l.with("key", v),
                    "--cert" => l.with_hex("cert", &std::fs::read(v).unwrap_or_else(|e| die(&format!("{v}: {e}")))),
                    _ => die("remember-eap SSID --method M --identity NAME [--anonymous NAME] [--domain D] [--ca FILE.der] [--key ID --cert FILE.der]"),
                };
            }
            if method != "tls" {
                let mut pass = Zeroizing::new(String::new());
                std::io::stdin().lock().read_line(&mut pass).ok();
                l = l.with_hex("secret", pass.trim_end_matches(['\n', '\r']).as_bytes());
            }
            let r = Peer::connect(&keys).call(&l);
            println!("{}", show(&r));
            exit((r.verb != "ok") as i32);
        }
        "eap-key" => {
            let ssid = ssid_arg();
            let usage = || -> ! { die("eap-key SSID --cn NAME --out FILE.der") };
            let (mut cn, mut out) = (None, None);
            let mut a = args[2..].iter();
            while let Some(x) = a.next() {
                let v = a.next().unwrap_or_else(|| usage());
                match x.as_str() {
                    "--cn" => cn = Some(v.clone()),
                    "--out" => out = Some(v.clone()),
                    _ => usage(),
                }
            }
            let (Some(cn), Some(out)) = (cn, out) else { usage() };
            let r = Peer::connect(&keys).call(&Line::new("eap-key").with_hex("ssid", &ssid).with_hex("cn", cn.as_bytes()));
            let (Some(id), Some(csr)) = (r.get("id"), r.hex("csr")) else {
                println!("{}", show(&r));
                exit(1);
            };
            std::fs::write(&out, &csr).unwrap_or_else(|e| die(&format!("{out}: {e}")));
            println!("key id={id} csr={out}");
        }
        "eap-seen" | "eap-trust" => {
            let r = Peer::connect(&keys).call(&Line::new(&args[0]).with_hex("ssid", &ssid_arg()));
            println!("{}", show(&r));
            exit((r.verb == "error") as i32);
        }
        "forget" => {
            let r = Peer::connect(&keys).call(&Line::new("forget").with_hex("ssid", &ssid_arg()));
            println!("{}", show(&r));
            exit((r.verb != "ok") as i32);
        }
        "join" => {
            let ssid = ssid_arg();
            let mut open = false;
            let mut wpa3 = false;
            let mut eap = false;
            let mut mac = "network".to_string();
            let mut wait = 60u64;
            let mut dhcp: Option<String> = None;
            let mut a = args[2..].iter();
            while let Some(x) = a.next() {
                match x.as_str() {
                    "--open" => open = true,
                    "--wpa3" => wpa3 = true,
                    "--eap" => eap = true,
                    "--mac" => mac = a.next().cloned().unwrap_or_default(),
                    "--wait" => wait = a.next().and_then(|v| v.parse().ok()).unwrap_or(60),
                    "--dhcp" => dhcp = a.next().cloned(),
                    _ => die("join SSID [--open | --wpa3 | --eap] [--mac network|random|device] [--wait SECS] [--dhcp IFACE]"),
                }
            }
            if !open {
                let r = Peer::connect(&keys).call(&Line::new("prepare").with_hex("ssid", &ssid));
                if r.verb != "ok" {
                    die(&format!("no credential for this network ({})", show(&r)));
                }
            }
            let mut p = Peer::connect(&mlme);
            let sec = select_security_mode(open, wpa3, eap);
            p.send(&Line::new("join").with_hex("ssid", &ssid).with("security", sec).with("mac", &mac));
            let start = Instant::now();
            let end = start + Duration::from_secs(wait);
            loop {
                let Some(l) = p.next(end) else { die("join timed out") };
                println!("{:>7.2}s {}", start.elapsed().as_secs_f64(), show(&l));
                std::io::stdout().flush().ok();
                match (l.verb.as_str(), l.get("state")) {
                    ("state", Some("authorized")) => break,
                    ("state", Some("failed" | "disconnected")) | ("error", _) => exit(1),
                    _ => {}
                }
            }
            if let Some(ifc) = dhcp {
                // atrium-net runs DHCP once the port is open (wifi.md §3.5).
                // Until the jailed client (decision 15), FreeBSD's dhclient.
                let st = Command::new("dhclient").arg(&ifc).status().unwrap_or_else(|e| die(&format!("dhclient: {e}")));
                if !st.success() {
                    die("dhclient failed");
                }
                let out = Command::new("ifconfig").arg(&ifc).arg("inet").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
                for line in out.lines().filter(|l| l.trim_start().starts_with("inet ")) {
                    println!("{:>7.2}s address {}", start.elapsed().as_secs_f64(), line.trim());
                }
            }
        }
        "country" => {
            let cc = args.get(1).cloned().unwrap_or_default().to_ascii_uppercase();
            let mut p = Peer::connect(&mlme);
            p.send(&Line::new("country").with("cc", &cc));
            let end = Instant::now() + Duration::from_secs(5);
            while let Some(l) = p.next(end) {
                if l.verb == "ok" || l.verb == "error" {
                    println!("{}", show(&l));
                    exit((l.verb != "ok") as i32);
                }
            }
            die("no answer");
        }
        "watch" => {
            let secs = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(10u64);
            let mut p = Peer::connect(&mlme);
            let start = Instant::now();
            let end = start + Duration::from_secs(secs);
            while let Some(l) = p.next(end) {
                println!("{:>7.2}s {}", start.elapsed().as_secs_f64(), show(&l));
                std::io::stdout().flush().ok();
            }
        }
        "leave" | "status" => {
            let mut p = Peer::connect(&mlme);
            p.send(&Line::new(cmd));
            let end = Instant::now() + Duration::from_secs(5);
            while let Some(l) = p.next(end) {
                println!("{}", show(&l));
                if l.verb == "status" || l.get("state") == Some("disconnected") || l.verb == "error" {
                    break;
                }
            }
        }
        _ => {
            eprintln!("usage: aura-ctl [--mlme PATH] [--keys PATH] scan|remember SSID|forget SSID|join SSID [--open|--wpa3] [--mac P] [--wait S] [--dhcp IF]|watch S|country CC|leave|status");
            exit(2);
        }
    }
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn ssid_security_mode_and_country_code() {
        assert!(!is_printable_ascii_ssid(b""));
        assert!(is_printable_ascii_ssid(b"Atrium WiFi"));
        assert!(!is_printable_ascii_ssid(b"bad\nss"));
        assert!(!is_printable_ascii_ssid(&[b'a'; 33]));
        assert_eq!(select_security_mode(true, true, true), "open");
        assert_eq!(select_security_mode(false, true, true), "sae");
        assert_eq!(select_security_mode(false, false, true), "eap");
        assert_eq!(select_security_mode(false, false, false), "psk");
        assert!(is_valid_country_code(b"00"));
        assert!(is_valid_country_code(b"US"));
        assert!(!is_valid_country_code(b"us"));
        assert!(!is_valid_country_code(b"USA"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(35)]
    fn verify_is_printable_ascii_ssid() {
        let buf: [u8; 33] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 33);
        let ok = is_printable_ascii_ssid(&buf[..len]);
        if len == 0 || len > 32 {
            assert!(!ok);
        }
        if ok {
            let idx: usize = kani::any();
            kani::assume(idx < len);
            let c = buf[idx];
            assert!(c >= 0x20 && c <= 0x7e);
        }
    }

    #[kani::proof]
    fn verify_select_security_mode() {
        let open: bool = kani::any();
        let wpa3: bool = kani::any();
        let eap: bool = kani::any();
        let mode = select_security_mode(open, wpa3, eap).as_bytes();
        if open {
            assert!(matches!(mode, b"open"));
        } else if wpa3 {
            assert!(matches!(mode, b"sae"));
        } else if eap {
            assert!(matches!(mode, b"eap"));
        } else {
            assert!(matches!(mode, b"psk"));
        }
    }

    #[kani::proof]
    fn verify_is_valid_country_code() {
        let buf: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 3);
        let ok = is_valid_country_code(&buf[..len]);
        if len != 2 {
            assert!(!ok);
        } else if ok {
            assert!(
                (buf[0] == b'0' && buf[1] == b'0')
                    || (buf[0].is_ascii_uppercase() && buf[1].is_ascii_uppercase())
            );
        }
    }
}
