//! vinculum-ctl: the `bluetooth-control` CLI and pairing agent (spec §13).
//!
//! ```text
//! vinculum-ctl [-s SOCKET] status
//! vinculum-ctl [-s SOCKET] devices
//! vinculum-ctl [-s SOCKET] scan [SECS]
//! vinculum-ctl [-s SOCKET] pair NAME|ADDR [--classic] [--yes] [--timeout SECS]
//! vinculum-ctl [-s SOCKET] connect|disconnect|remove ADDR
//! vinculum-ctl [-s SOCKET] agent [--yes]
//! ```
//!
//! `pair` scans for a device by name (or takes its address), pairs it and
//! acts as the pairing agent meanwhile: it shows the number to compare or
//! the passkey to type and asks on the terminal, or answers yes with
//! `--yes` (scripts and tests; on a real machine the point of the prompt
//! is that a person checks it). `--classic` pages a Classic (BR/EDR)
//! device by address instead. `agent` stays connected and answers prompts
//! for pairings started elsewhere.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use vinculum_control::{encode, Addr, Event, Prompt, Reader, Request};

const DEFAULT_SOCKET: &str = "/var/run/vinculum/control.sock";
const MAX_TIMEOUT_SECS: u64 = 3600;

fn clamp_timeout_secs(secs: u64) -> u64 {
    secs.clamp(1, MAX_TIMEOUT_SECS)
}

fn validate_passkey(v: u32) -> Option<u32> {
    (v <= 999_999).then_some(v)
}

fn confirm_accepted(yes_flag: bool, reply: &str) -> bool {
    yes_flag || reply.eq_ignore_ascii_case("y")
}

struct Conn {
    sock: UnixStream,
    reader: Reader,
}

impl Conn {
    fn open(path: &str, agent: bool) -> Conn {
        let sock = UnixStream::connect(path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
        let mut c = Conn { sock, reader: Reader::default() };
        c.call(Request::Hello { agent });
        c
    }

    fn send(&mut self, r: &Request) {
        self.sock.write_all(&encode(r)).unwrap_or_else(|e| die(&format!("send: {e}")));
    }

    /// The next event, or None at the deadline.
    fn next(&mut self, deadline: Option<Instant>) -> Option<Event> {
        loop {
            match self.reader.next::<Event>() {
                Ok(Some(e)) => return Some(e),
                Ok(None) => {}
                Err(_) => die("malformed message from vinculumd"),
            }
            let t = match deadline {
                Some(d) => Some(d.checked_duration_since(Instant::now()).filter(|t| !t.is_zero())?),
                None => None,
            };
            self.sock.set_read_timeout(t).expect("timeout");
            let mut buf = [0u8; 4096];
            match self.sock.read(&mut buf) {
                Ok(0) => die("vinculumd closed the connection"),
                Ok(n) => self.reader.push(&buf[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return None,
                Err(e) => die(&format!("read: {e}")),
            }
        }
    }

    /// Sends a request and returns its reply, printing unsolicited events
    /// that arrive first.
    fn call(&mut self, r: Request) -> Event {
        self.send(&r);
        loop {
            let e = self.next(Some(Instant::now() + Duration::from_secs(10))).unwrap_or_else(|| die("no reply"));
            match e {
                Event::Ok | Event::Error { .. } | Event::Status { .. } | Event::Devices { .. } => return e,
                other => print_event(&other),
            }
        }
    }

    fn ok(&mut self, r: Request) {
        if let Event::Error { why } = self.call(r) {
            die(&why);
        }
    }
}

fn die(why: &str) -> ! {
    eprintln!("vinculum-ctl: {why}");
    std::process::exit(1)
}

fn print_event(e: &Event) {
    match e {
        Event::Found { address, name, rssi, class_of_device } => {
            let kind = class_of_device.map_or(String::new(), |c| format!(" classic {c:06x}"));
            println!("found {address} {} (rssi {rssi}){kind}", name.as_deref().unwrap_or("-"))
        }
        Event::Connected { address, encrypted } => println!("connected {address}{}", if *encrypted { " (encrypted)" } else { "" }),
        Event::Disconnected { address, reason } => println!("disconnected {address} ({reason})"),
        Event::Paired { address, authenticated, keyboard_allowed } => println!(
            "paired {address} ({}; keyboard {})",
            if *authenticated { "authenticated" } else { "unauthenticated" },
            if *keyboard_allowed { "allowed" } else { "not allowed" }
        ),
        Event::Battery { address, percent } => println!("battery {address} {percent}%"),
        Event::PairingFailed { address, why } => println!("pairing {address} failed: {why}"),
        Event::Prompt { address, prompt } => println!("prompt {address}: {prompt:?}"),
        Event::Error { why } => println!("error: {why}"),
        other => println!("{other:?}"),
    }
}

fn ask(q: &str) -> String {
    print!("{q} ");
    let _ = std::io::stdout().flush();
    let mut l = String::new();
    std::io::stdin().lock().read_line(&mut l).unwrap_or(0);
    l.trim().to_string()
}

/// Answers one prompt as the agent.
fn answer(c: &mut Conn, address: Addr, p: Prompt, yes: bool) {
    match p {
        Prompt::Confirm { number } => {
            match number {
                Some(n) => println!("{address}: does the device show {n:06}?"),
                None => println!("{address}: pair (no number to compare: Just Works)?"),
            }
            let reply = if yes { String::new() } else { ask("[y/N]") };
            let ok = confirm_accepted(yes, &reply);
            c.send(&Request::Confirm { address, yes: ok });
        }
        Prompt::Display { passkey } => println!("{address}: type {passkey:06} on the device"),
        Prompt::EnterPasskey => {
            let p = if yes {
                None
            } else {
                ask("passkey shown on the device:")
                    .parse::<u32>()
                    .ok()
                    .and_then(validate_passkey)
            };
            c.send(&Request::Passkey { address, passkey: p });
        }
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut socket = std::env::var("VINCULUM_CONTROL").unwrap_or_else(|_| DEFAULT_SOCKET.into());
    if args.first().map(String::as_str) == Some("-s") && args.len() > 1 {
        socket = args[1].clone();
        args.drain(..2);
    }
    let flag = |a: &mut Vec<String>, f: &str| a.iter().position(|x| x == f).map(|i| a.remove(i)).is_some();
    let yes = flag(&mut args, "--yes");
    let classic = flag(&mut args, "--classic");
    let timeout = match args.iter().position(|x| x == "--timeout") {
        Some(i) if i + 1 < args.len() => {
            let v: u64 = args[i + 1].parse().unwrap_or_else(|_| die("--timeout SECS"));
            args.drain(i..i + 2);
            clamp_timeout_secs(v)
        }
        _ => 30u64,
    };
    let addr = |a: Option<&String>| -> Addr { a.unwrap_or_else(|| die("needs an address")).parse().unwrap_or_else(|e| die(e)) };
    match args.first().map(String::as_str) {
        Some("status") => {
            let mut c = Conn::open(&socket, false);
            println!("{:?}", c.call(Request::Status));
        }
        Some("power") => {
            let on = match args.get(1).map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => die("power on|off"),
            };
            let mut c = Conn::open(&socket, false);
            c.ok(Request::Power { on });
        }
        Some("devices") => {
            let mut c = Conn::open(&socket, false);
            if let Event::Devices { devices } = c.call(Request::Devices) {
                for d in devices {
                    println!(
                        "{} {:?} {}{}{}{}{}",
                        d.address,
                        d.name,
                        if d.authenticated { "authenticated" } else { "unauthenticated" },
                        if d.secure_connections { "" } else { ", weaker key (no Secure Connections)" },
                        if d.keyboard_allowed { ", keyboard allowed" } else { "" },
                        if d.connected { ", connected" } else { "" },
                        d.battery.map_or(String::new(), |p| format!(", battery {p}%"))
                    );
                }
            }
        }
        Some("scan") => {
            let secs: u64 = clamp_timeout_secs(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10));
            let mut c = Conn::open(&socket, false);
            c.ok(Request::Scan { on: true });
            let end = Instant::now() + Duration::from_secs(secs);
            while let Some(e) = c.next(Some(end)) {
                print_event(&e);
            }
            c.ok(Request::Scan { on: false });
        }
        Some("connect") => {
            // Waits until the link is encrypted with the bond.
            let a = addr(args.get(1));
            let mut c = Conn::open(&socket, false);
            c.ok(Request::Connect { address: a });
            let end = Instant::now() + Duration::from_secs(timeout);
            loop {
                match c.next(Some(end)) {
                    Some(e @ Event::Connected { address, encrypted: true }) if address == a => {
                        print_event(&e);
                        return;
                    }
                    Some(e @ (Event::Error { .. } | Event::Disconnected { .. })) => {
                        print_event(&e);
                        std::process::exit(1);
                    }
                    Some(e) => print_event(&e),
                    None => die("connect timed out"),
                }
            }
        }
        Some("audio") => {
            let address = addr(args.get(1));
            let allowed = match args.get(2).map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => die("audio ADDR on|off"),
            };
            Conn::open(&socket, false).ok(Request::SetAudio { address, allowed });
        }
        Some(cmd @ ("disconnect" | "remove")) => {
            let a = addr(args.get(1));
            let mut c = Conn::open(&socket, false);
            c.ok(if cmd == "disconnect" { Request::Disconnect { address: a } } else { Request::Remove { address: a } });
        }
        Some("pair") => {
            let target = args.get(1).unwrap_or_else(|| die("pair NAME|ADDR")).clone();
            let mut c = Conn::open(&socket, true);
            let end = Instant::now() + Duration::from_secs(timeout);
            let address = match target.parse::<Addr>() {
                Ok(a) => a,
                Err(_) => {
                    c.ok(Request::Scan { on: true });
                    let found = loop {
                        match c.next(Some(end)) {
                            Some(Event::Found { address, name: Some(n), .. }) if n == target => break address,
                            Some(_) => {}
                            None => die(&format!("no device named {target:?} found")),
                        }
                    };
                    println!("found {target} at {found}");
                    found
                }
            };
            c.ok(if classic { Request::PairClassic { address } } else { Request::Pair { address } });
            loop {
                match c.next(Some(end)) {
                    Some(Event::Prompt { address: a, prompt }) => answer(&mut c, a, prompt, yes),
                    Some(e @ Event::Paired { .. }) if matches!(e, Event::Paired { address: a, .. } if a == address) => {
                        print_event(&e);
                        return;
                    }
                    Some(e @ Event::PairingFailed { .. }) => {
                        print_event(&e);
                        std::process::exit(1);
                    }
                    Some(Event::Ok) => {}
                    Some(e) => print_event(&e),
                    None => die("pairing timed out"),
                }
            }
        }
        Some("watch") => {
            // Events as they come (connections, battery levels), without
            // being the pairing agent; for SECS seconds, or until it ends.
            let mut c = Conn::open(&socket, false);
            let end = args.get(1).map(|s| {
                let secs: u64 = s.parse().unwrap_or_else(|_| die("watch [SECS]"));
                Instant::now() + Duration::from_secs(clamp_timeout_secs(secs))
            });
            while let Some(e) = c.next(end) {
                print_event(&e);
            }
        }
        Some("agent") => {
            let mut c = Conn::open(&socket, true);
            println!("pairing agent ready");
            while let Some(e) = c.next(None) {
                match e {
                    Event::Prompt { address, prompt } => answer(&mut c, address, prompt, yes),
                    Event::Ok => {}
                    e => print_event(&e),
                }
            }
        }
        _ => die("usage: vinculum-ctl [-s SOCKET] status|power on|off|devices|scan [SECS]|pair NAME|ADDR [--classic] [--yes]|connect|disconnect|remove ADDR|audio ADDR on|off|watch [SECS]|agent [--yes]"),
    }
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn timeout_passkey_and_confirmation_policy() {
        assert_eq!(clamp_timeout_secs(0), 1);
        assert_eq!(clamp_timeout_secs(45), 45);
        assert_eq!(clamp_timeout_secs(u64::MAX), MAX_TIMEOUT_SECS);
        assert_eq!(validate_passkey(0), Some(0));
        assert_eq!(validate_passkey(999_999), Some(999_999));
        assert_eq!(validate_passkey(1_000_000), None);
        assert!(confirm_accepted(true, ""));
        assert!(confirm_accepted(false, "y"));
        assert!(confirm_accepted(false, "Y"));
        assert!(!confirm_accepted(false, "yes"));
        assert!(!confirm_accepted(false, "n"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_clamp_timeout_secs() {
        let s: u64 = kani::any();
        let c = clamp_timeout_secs(s);
        assert!(c >= 1 && c <= MAX_TIMEOUT_SECS);
    }

    #[kani::proof]
    fn verify_validate_passkey_range() {
        let v: u32 = kani::any();
        match validate_passkey(v) {
            Some(p) => assert!(p == v && p <= 999_999),
            None => assert!(v > 999_999),
        }
    }

    #[kani::proof]
    fn verify_confirm_accepted_policy() {
        let yes_flag: bool = kani::any();
        let choice: u8 = kani::any();
        let reply = match choice & 3 {
            0 => "",
            1 => "y",
            2 => "Y",
            _ => "n",
        };
        let accepted = confirm_accepted(yes_flag, reply);
        if yes_flag {
            assert!(accepted);
        } else {
            assert_eq!(accepted, (choice & 3) == 1 || (choice & 3) == 2);
        }
    }
}
