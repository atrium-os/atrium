//! atrium-dispensatord: gives each device to exactly one owner
//! (docs/spec/device-assignment.md §4).
//!
//! Reads `devices.d/*.toml`, the devices present (`devinfo -v`) and then
//! devd's events, and as root:
//!
//! - shows a granted node in a service's own devfs mount
//!   (`devfs -m <mount> rule apply path <node> unhide`), re-applied every
//!   `reshow_secs` because a restarted service gets a fresh mount;
//! - starts a driver's jail per device through jaild (`CreateJail` with
//!   `devfs_grant` = that node, plus `devfs_grants` for a device that is
//!   several, no network, the driver's sysfil profile), holding its
//!   procdesc; stops it when the device goes;
//! - serves a partition (a `disk` rule's FUSE driver) only while a human
//!   session is active and unlocked, as that human (media.rs); the session
//!   ejects one through the media socket;
//! - takes a USB interface from a kernel driver when a `usb` rule with
//!   `detach_kernel` names it (`usbconfig ... detach_kernel_driver`);
//! - leaves everything else hidden.
//!
//! It never reads a device byte: the kernel classifies, jailed drivers parse.
//! Took over portcullisd's identity-device agent (sigillum.md §5.1) on
//! 2026-11-13 with the same behaviour, now driven by rules.
//!
//! ```text
//! atrium-dispensatord [--rules DIR] [--jaild-socket PATH] [--state FILE]
//! atrium-dispensatord --check [--rules DIR]          validate, print, exit
//! atrium-dispensatord --plan FILE [--devinfo FILE]   print the ops for devd lines
//! atrium-dispensatord --media [--media-socket PATH]  list the partitions served
//! atrium-dispensatord --eject PART [--media-socket PATH]
//! atrium-dispensatord --media-watch [--media-socket PATH]   print events
//! atrium-dispensatord --devices [--devices-socket PATH]     the Devices list
//! atrium-dispensatord --grant PART PATH --jail NAME --uid U [--gid G] [--ro]
//! atrium-dispensatord --revoke JAIL      (root: a folder of a stick in an app's jail, §4.8)
//! atrium-dispensatord --attach-all       (the file manager, from its jail: every stick)
//! atrium-dispensatord --open PART PATH [--write]   (root: print the file, as handed over)
//! atrium-dispensatord --connect[-at-login] HOST PORT PATH USER FINGERPRINT   (the file manager: a share)
//! atrium-dispensatord --at-login PART on|off|ask   (the file manager: connect it at login?)
//! atrium-dispensatord --format PART PERSONA LABEL --recovery --backup   (a backup disk)
//! atrium-dispensatord --backup-to|--backup-stop PART PERSONA   (back a persona up to it, or stop)
//! ```
//!
//! The media socket speaks Aqueduct class `media` (atrium-media, §6.6):
//! list, eject and a subscription to added/removed events, for root or the
//! active session's user. The devices socket speaks class `devices`
//! (atrium-devices, §6.10): every device, its owner, and why one has none,
//! for the same callers.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::process::ExitCode;

use dispensator::plan::Planner;
use dispensator::rules::Rules;

const RULES_DIR: &str = "/usr/local/etc/atrium/devices.d";
const JAILD_SOCKET: &str = "/var/run/atrium/jaild.sock";
const STATE_FILE: &str = "/var/run/atrium/dispensator.state";
const MEDIA_SOCKET: &str = "/atrium/sockets/removable-media/removable-media.sock";
const DEVICES_SOCKET: &str = "/atrium/sockets/device-list/device-list.sock";

struct Args {
    rules: PathBuf,
    jaild: String,
    state: PathBuf,
    check: bool,
    plan: Option<PathBuf>,
    devinfo: Option<PathBuf>,
    /// Refuse rule files not owned by root or writable by others. On by
    /// default for the daemon; `--check` and `--plan` take files as they are.
    strict: bool,
    seat: PathBuf,
    media_socket: PathBuf,
    devices_socket: PathBuf,
    devices_cmd: bool,
    grant: Option<atrium_media::Grant>,
    grant_jail: String,
    grant_uid: u32,
    grant_gid: Option<u32>,
    grant_ro: bool,
    open: Option<atrium_media::Open>,
    open_write: bool,
    /// Client: `list` or `eject PART`.
    media_cmd: Option<String>,
    recovery: bool,
    backup: bool,
}

fn args() -> Result<Args, String> {
    let mut a = Args {
        rules: RULES_DIR.into(),
        jaild: JAILD_SOCKET.into(),
        state: STATE_FILE.into(),
        check: false,
        plan: None,
        devinfo: None,
        strict: true,
        seat: dispensator::media::SEAT_FILE.into(),
        media_socket: MEDIA_SOCKET.into(),
        devices_socket: DEVICES_SOCKET.into(),
        devices_cmd: false,
        grant: None,
        grant_jail: String::new(),
        grant_uid: 0,
        grant_gid: None,
        grant_ro: false,
        open: None,
        open_write: false,
        media_cmd: None,
        recovery: false,
        backup: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        let mut val = || it.next().ok_or(format!("{x} needs a value"));
        match x.as_str() {
            "--rules" => a.rules = val()?.into(),
            "--jaild-socket" => a.jaild = val()?,
            "--state" => a.state = val()?.into(),
            "--check" => a.check = true,
            "--plan" => a.plan = Some(val()?.into()),
            "--devinfo" => a.devinfo = Some(val()?.into()),
            "--seat" => a.seat = val()?.into(),
            "--media-socket" => a.media_socket = val()?.into(),
            "--media" => a.media_cmd = Some("list".into()),
            "--media-watch" => a.media_cmd = Some("watch".into()),
            "--eject" => a.media_cmd = Some(format!("eject {}", val()?)),
            // Erase PART and seal it for PERSONA (tessera-encryption.md §7.1).
            "--format" => {
                let part = val()?;
                let persona = it.next().ok_or("--format needs PART PERSONA LABEL")?;
                let label = it.next().ok_or("--format needs PART PERSONA LABEL")?;
                a.media_cmd = Some(format!("format {part} {persona} {label}"));
            }
            // With --format: also make a recovery code (§7.4), printed once.
            "--recovery" => a.recovery = true,
            // With --format (and --recovery): make it a backup disk
            // (backup.md §13.1).
            "--backup" => a.backup = true,
            // Open a Locked stick with its recovery code, read from stdin
            // (never an argument): keep its key in PERSONA, or `once`.
            // "Open read-only?" for an older copy (§8).
            "--open-older" => a.media_cmd = Some(format!("open-older {}", val()?)),
            "--make-current" => a.media_cmd = Some(format!("make-current {}", val()?)),
            // "Forget this stick's key" (§9).
            "--forget" => a.media_cmd = Some(format!("forget {}", val()?)),
            // Remove a stick's recovery code (§7.4).
            "--remove-code" => a.media_cmd = Some(format!("remove-code {}", val()?)),
            // Back up PERSONA to the backup disk PART, or stop (backup.md
            // §13.2); Sigillum asks the person first.
            "--backup-to" | "--backup-stop" => {
                let part = val()?;
                let persona = it.next().ok_or(format!("{x} needs PART PERSONA"))?;
                a.media_cmd = Some(format!("{} {part} {persona}", x.trim_start_matches("--")));
            }
            "--adopt" => {
                let part = val()?;
                let persona = it.next().ok_or("--adopt needs PART PERSONA keep|once")?;
                let keep = it.next().ok_or("--adopt needs PART PERSONA keep|once")?;
                a.media_cmd = Some(format!("adopt {part} {persona} {keep}"));
            }
            // Tests: what the file manager asks for a share.
            "--learn" => a.media_cmd = Some(format!("learn {}", val()?)),
            "--connect" | "--connect-at-login" => {
                let mut v = Vec::new();
                for _ in 0..5 {
                    v.push(it.next().ok_or("--connect needs HOST PORT PATH USER FINGERPRINT")?);
                }
                let login = if x == "--connect-at-login" { " login" } else { "" };
                a.media_cmd = Some(format!("connect {}{login}", v.join(" ")));
            }
            // PART, then `on`, `off` or `ask`.
            "--at-login" => {
                let part = val()?;
                let on = it.next().ok_or("--at-login needs PART on|off|ask")?;
                a.media_cmd = Some(format!("at-login {part} {on}"));
            }
            "--devices-socket" => a.devices_socket = val()?.into(),
            "--devices" => a.devices_cmd = true,
            "--grant" => {
                let part = val()?;
                let path = it.next().ok_or("--grant needs PART PATH")?;
                a.grant = Some(atrium_media::Grant { part, path, jail: String::new(), uid: 0, gid: 0, read_only: false });
            }
            "--jail" => a.grant_jail = val()?,
            "--uid" => a.grant_uid = val()?.parse().map_err(|_| "--uid: a number")?,
            "--gid" => a.grant_gid = Some(val()?.parse().map_err(|_| "--gid: a number")?),
            "--ro" => a.grant_ro = true,
            "--revoke" => a.media_cmd = Some(format!("revoke {}", val()?)),
            "--attach-all" => a.media_cmd = Some("attach-all".into()),
            // The picker's request (scrinium.md §4.3): PART PATH APP_UID.
            "--picked" => {
                let part = val()?;
                let path = it.next().ok_or("--picked needs PART PATH APP_UID")?;
                let uid = it.next().ok_or("--picked needs PART PATH APP_UID")?;
                a.media_cmd = Some(format!("picked {part} {uid} {path}"));
            }
            "--open" => {
                let part = val()?;
                let path = it.next().ok_or("--open needs PART PATH")?;
                a.open = Some(atrium_media::Open { part, path, write: false });
            }
            "--write" => a.open_write = true,
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown argument {x}")),
        }
    }
    if a.check || a.plan.is_some() {
        a.strict = false;
    }
    Ok(a)
}

/// The arcad call dispensatord makes as `_dispensator-vk` (sealed.rs): one
/// request, one line out.
fn arca_vk(args: &[String]) -> ExitCode {
    use dispensator::sealed::arca;
    // adopt's code comes on stdin, never in the arguments (ps shows those).
    let mut code = String::new();
    match args.first().map(String::as_str) {
        Some("adopt") => {
            let _ = std::io::stdin().read_line(&mut code);
        }
        // The names, hex, bounded.
        Some("gk-names") => {
            use std::io::Read;
            let _ = std::io::stdin().take(2 * dispensator::sealed::NAMES_TEXT_MAX as u64 + 2).read_to_string(&mut code);
        }
        _ => {}
    }
    let Some((op, body)) = arca::request(args, code.trim()) else {
        println!("status 254");
        return ExitCode::from(2);
    };
    let sock = std::env::var("ARCA_SOCKET").unwrap_or_else(|_| arca::SOCKET.into());
    match std::os::unix::net::UnixStream::connect(&sock).and_then(|mut s| arca::call(&mut s, op, &body)) {
        Ok((st, b)) => println!("{}", arca::answer(op, st, &b)),
        Err(e) => println!("status 253 {e}"),
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("--arca-vk") {
        return arca_vk(&argv[1..]);
    }
    let a = match args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("atrium-dispensatord: {e}");
            }
            eprintln!("usage: atrium-dispensatord [--rules DIR] [--jaild-socket PATH] [--state FILE] | --check [--rules DIR] | --plan FILE [--devinfo FILE] [--rules DIR] [--devices] | --devices | --media | --eject PART");
            return ExitCode::from(2);
        }
    };
    if let Some(g) = &a.grant {
        let g = atrium_media::Grant { jail: a.grant_jail.clone(), uid: a.grant_uid, gid: a.grant_gid.unwrap_or(a.grant_uid), read_only: a.grant_ro, ..g.clone() };
        return match atrium_media::client::grant(&a.media_socket, &g) {
            Ok(m) => {
                println!("ok {m}");
                ExitCode::SUCCESS
            }
            Err((st, m)) => {
                println!("error {m} (status {st})");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(o) = &a.open {
        let o = atrium_media::Open { write: a.open_write, ..o.clone() };
        return match atrium_media::client::open(&a.media_socket, &o) {
            Ok(mut f) => {
                use std::io::Write;
                let mut out = std::io::stdout().lock();
                if o.write {
                    // Proves the descriptor writes: append a line, read it all.
                    use std::io::Seek;
                    let _ = f.seek(std::io::SeekFrom::End(0)).and_then(|_| f.write_all(b"written through the descriptor\n"));
                    let _ = f.rewind();
                }
                match std::io::copy(&mut f, &mut out) {
                    Ok(_) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("error reading: {e}");
                        ExitCode::FAILURE
                    }
                }
            }
            Err((st, m)) => {
                println!("error {m} (status {st})");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(cmd) = &a.media_cmd {
        return media_client(&a.media_socket, cmd, a.recovery, a.backup);
    }
    if a.devices_cmd && a.plan.is_none() {
        return match atrium_devices::client::list(&a.devices_socket) {
            Ok(ds) => {
                println!("ok {} devices", ds.len());
                print_devices(&ds);
                ExitCode::SUCCESS
            }
            Err(e) => {
                println!("error {e}");
                ExitCode::FAILURE
            }
        };
    }
    let rules = match Rules::load_dir(&a.rules, a.strict) {
        Ok(r) => r,
        Err(e) => {
            // Fail closed: with no valid rules, no device goes to anyone.
            eprintln!("atrium-dispensatord: rules: {e}");
            return ExitCode::FAILURE;
        }
    };
    if a.check {
        for (r, o) in &rules.rules {
            println!(
                "rule {} class={} priority={} pages={:04x?} driver={:?} usb={:02x?} ids={:?} detach_kernel={} nodes={:?} owner={o:?}",
                r.name, r.class, r.priority, r.any_page, r.driver, r.usb_interface, r.usb_ids, r.detach_kernel, r.nodes
            );
        }
        for (n, d) in &rules.drivers {
            println!("driver {n} exec={} uid={} ruleset={} sysfil={} jail={}", d.exec, d.uid, d.devfs_ruleset, d.sysfil, d.jail);
        }
        for (n, s) in &rules.services {
            println!("service {n} devfs={} reshow={}s", s.devfs, s.reshow_secs);
        }
        return ExitCode::SUCCESS;
    }
    if let Some(p) = &a.plan {
        let mut pl = Planner::new(rules);
        let mut ops = Vec::new();
        if let Some(d) = &a.devinfo {
            match std::fs::read_to_string(d) {
                Ok(t) => ops.extend(pl.devinfo(&t)),
                Err(e) => {
                    eprintln!("atrium-dispensatord: {}: {e}", d.display());
                    return ExitCode::FAILURE;
                }
            }
        }
        match std::fs::read_to_string(p) {
            Ok(t) => t.lines().for_each(|l| ops.extend(pl.line(l))),
            Err(e) => {
                eprintln!("atrium-dispensatord: {}: {e}", p.display());
                return ExitCode::FAILURE;
            }
        }
        for o in ops {
            println!("{o:?}");
        }
        print!("{}", pl.state());
        if a.devices_cmd {
            print_devices(&pl.inventory(|_, _| false));
        }
        return ExitCode::SUCCESS;
    }
    run::serve(rules, a.jaild, a.state, a.seat, a.media_socket, a.devices_socket)
}

/// One line per device: name, bus, owner, then the details.
fn print_devices(ds: &[atrium_devices::Device]) {
    use atrium_devices::Owner;
    for d in ds {
        let o = match &d.owner {
            Owner::Driver { rule, driver, running } => format!("driver {driver} (rule {rule}){}", if *running { "" } else { ", not running" }),
            Owner::Service { rule, service, nodes } => format!("service {service} (rule {rule}) {}", nodes.join(",")),
            Owner::Kernel { driver, note: None } => format!("kernel {driver}"),
            Owner::Kernel { driver, note: Some(n) } => format!("kernel {driver}: {n}"),
            Owner::Nobody { why } => format!("nobody: {why}"),
        };
        println!("{} {} {o}{}", d.name, d.bus, if d.ids.is_empty() { String::new() } else { format!(" [{}]", d.ids) });
    }
}

/// One request to the daemon's media socket (Aqueduct `CLASS_MEDIA`);
/// prints the answer.
fn media_client(sock: &std::path::Path, cmd: &str, recovery: bool, backup: bool) -> ExitCode {
    if cmd == "attach-all" {
        return match atrium_media::client::attach_all(sock) {
            Ok(m) => {
                println!("ok {m}");
                ExitCode::SUCCESS
            }
            Err((st, m)) => {
                println!("error {m} (status {st})");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(rest) = cmd.strip_prefix("picked ") {
        let mut f = rest.splitn(3, ' ');
        let (Some(part), Some(uid), Some(path)) = (f.next(), f.next().and_then(|u| u.parse().ok()), f.next()) else {
            println!("error malformed");
            return ExitCode::FAILURE;
        };
        let p = atrium_media::Picked { part: part.into(), path: path.into(), app_uid: uid, read_only: std::env::var_os("PICKED_RO").is_some() };
        return match atrium_media::client::picked(sock, &p) {
            Ok(m) => {
                println!("ok {m}");
                ExitCode::SUCCESS
            }
            Err((st, m)) => {
                println!("error {m} (status {st})");
                ExitCode::FAILURE
            }
        };
    }
    let answer = |r: Result<String, (u8, String)>| match r {
        Ok(m) => {
            println!("ok {m}");
            ExitCode::SUCCESS
        }
        Err((st, m)) => {
            println!("error {m} (status {st})");
            ExitCode::FAILURE
        }
    };
    // `https://HOST` for WebDAV, `smb://HOST` for SMB, else SFTP.
    let proto_of = |h: &str| -> (atrium_media::ShareProto, String, u16) {
        if let Some(h) = h.strip_prefix("https://") {
            (atrium_media::ShareProto::Webdav, h.to_string(), 443)
        } else if let Some(h) = h.strip_prefix("smb://") {
            (atrium_media::ShareProto::Smb, h.to_string(), 445)
        } else {
            (atrium_media::ShareProto::Sftp, h.to_string(), 22)
        }
    };
    if let Some(rest) = cmd.strip_prefix("learn ") {
        let (proto, rest, default) = proto_of(rest);
        let (host, port) = rest.rsplit_once(':').and_then(|(h, p)| Some((h.to_string(), p.parse().ok()?))).unwrap_or((rest.clone(), default));
        return answer(atrium_media::client::learn(sock, &atrium_media::Learn { proto, host, port }));
    }
    if let Some(rest) = cmd.strip_prefix("connect ") {
        let f: Vec<&str> = rest.split(' ').collect();
        let (host, port, path, user, fp, at_login) = match f[..] {
            [h, p, pa, u, fp] => (h, p, pa, u, fp, false),
            [h, p, pa, u, fp, "login"] => (h, p, pa, u, fp, true),
            _ => {
                println!("error malformed");
                return ExitCode::FAILURE;
            }
        };
        let Ok(port) = port.parse() else {
            println!("error port");
            return ExitCode::FAILURE;
        };
        let (proto, host, _) = proto_of(host);
        let c = atrium_media::Connect { proto, host, port, path: path.into(), user: user.into(), fingerprint: fp.into(), read_only: false, at_login };
        return answer(atrium_media::client::connect(sock, &c));
    }
    if let Some(rest) = cmd.strip_prefix("format ") {
        let mut f = rest.splitn(3, ' ');
        let (Some(part), Some(persona), Some(label)) = (f.next(), f.next(), f.next()) else {
            println!("error malformed");
            return ExitCode::FAILURE;
        };
        return answer(atrium_media::client::format(sock, &atrium_media::Format { part: part.into(), persona: persona.into(), label: label.into(), recovery, backup }));
    }
    if let Some(part) = cmd.strip_prefix("make-current ") {
        return answer(atrium_media::client::make_current(sock, &atrium_media::Eject { part: part.into() }));
    }
    if let Some(part) = cmd.strip_prefix("remove-code ") {
        return answer(atrium_media::client::remove_code(sock, &atrium_media::Eject { part: part.into() }));
    }
    for (word, stop) in [("backup-to ", false), ("backup-stop ", true)] {
        if let Some(rest) = cmd.strip_prefix(word) {
            let Some((part, persona)) = rest.split_once(' ') else {
                println!("error malformed");
                return ExitCode::FAILURE;
            };
            return answer(atrium_media::client::backup(sock, &atrium_media::Backup { part: part.into(), persona: persona.into() }, stop));
        }
    }
    if let Some(part) = cmd.strip_prefix("forget ") {
        return answer(atrium_media::client::forget(sock, &atrium_media::Eject { part: part.into() }));
    }
    if let Some(part) = cmd.strip_prefix("open-older ") {
        return answer(atrium_media::client::open_older(sock, &atrium_media::Eject { part: part.into() }));
    }
    if let Some(rest) = cmd.strip_prefix("adopt ") {
        let f: Vec<&str> = rest.split(' ').collect();
        let code = std::io::stdin().lines().next().and_then(Result::ok);
        let (&[part, persona, keep], Some(code)) = (f.as_slice(), code) else {
            println!("error malformed (the code goes on stdin)");
            return ExitCode::FAILURE;
        };
        if keep != "keep" && keep != "once" {
            println!("error malformed: keep or once");
            return ExitCode::FAILURE;
        }
        return answer(atrium_media::client::adopt(sock, &atrium_media::Adopt { part: part.into(), persona: persona.into(), keep: keep == "keep", code: code.trim().into(), handle: [0; 16] }));
    }
    if let Some(rest) = cmd.strip_prefix("at-login ") {
        let (part, on) = rest.split_once(' ').unwrap_or((rest, "ask"));
        let on = match on {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        return answer(atrium_media::client::at_login(sock, &atrium_media::AtLogin { part: part.into(), on }));
    }
    match cmd.split_once(' ') {
        Some(("revoke", jail)) => match atrium_media::client::revoke(sock, jail) {
            Ok(m) => {
                println!("ok {m}");
                ExitCode::SUCCESS
            }
            Err((st, m)) => {
                println!("error {m} (status {st})");
                ExitCode::FAILURE
            }
        },
        Some(("eject", part)) => match atrium_media::client::eject(sock, part) {
            Ok(m) => {
                println!("ok {m}");
                ExitCode::SUCCESS
            }
            Err((st, m)) => {
                println!("error {m} (status {st})");
                ExitCode::FAILURE
            }
        },
        Some(_) | None if cmd == "watch" => {
            use std::io::Write;
            let mut ev = match atrium_media::client::Events::open(sock) {
                Ok(e) => e,
                Err(e) => {
                    println!("error {e}");
                    return ExitCode::FAILURE;
                }
            };
            loop {
                match ev.next() {
                    Ok(atrium_media::Event::Added(v)) => println!("added {} {}", v.part, v.mountpoint),
                    Ok(atrium_media::Event::Removed { part, ejected }) => println!("removed {part}{}", if ejected { " ejected" } else { "" }),
                    Err(_) => {
                        println!("end");
                        return ExitCode::SUCCESS;
                    }
                }
                let _ = std::io::stdout().flush();
            }
        }
        _ => match atrium_media::client::list(sock) {
            Ok(vs) => {
                println!("ok");
                for v in vs {
                    println!(
                        "{} {} {} {}{}{}{}{}{}{}",
                        v.part,
                        if v.mountpoint.is_empty() { "-" } else { &v.mountpoint },
                        v.size_bytes,
                        v.free_bytes,
                        if v.read_only { " ro" } else { "" },
                        if v.locked { " locked" } else { "" },
                        if v.recovery { " recovery" } else { "" },
                        if v.older { " older" } else { "" },
                        if v.persona.is_empty() { String::new() } else { format!(" persona={}", v.persona) },
                        // Last: a name may hold spaces.
                        if v.label.is_empty() { String::new() } else { format!(" name={}", v.label) }
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                println!("error {e}");
                ExitCode::FAILURE
            }
        },
    }
}


#[cfg(not(target_os = "freebsd"))]
mod run {
    use super::*;
    pub fn serve(_: Rules, _: String, _: PathBuf, _: PathBuf, _: PathBuf, _: PathBuf) -> ExitCode {
        eprintln!("atrium-dispensatord: the daemon runs on FreeBSD only (--check and --plan work anywhere)");
        ExitCode::FAILURE
    }
}

#[cfg(target_os = "freebsd")]
#[allow(unsafe_code)] // poll(2) and adopting jaild's procdesc
mod run {
    use std::collections::BTreeMap;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use atrium_devevents::DeviceWatcher;
    use dispensator::jail::{plan, stop_names, JailPlan};
    use dispensator::media::{Act, Media, Session};
    use dispensator::plan::{Op, Vars};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{mpsc, Arc, Mutex};

    use atrium_devices::server as dserver;
    use atrium_media::{server as mserver, status as mstatus, Volume};
    use jaild::client::Client;
    use jaild::protocol::{CreateJailRequest, ExecSpec, FuseServe, MountKind, MountSpec, NetworkConfig, Request, Response};

    use super::*;

    /// Only dispensatord can change names in this directory. Dropping the
    /// publication on detach or failed launch removes this instance's name.
    struct SocketName(PathBuf);

    impl Drop for SocketName {
        fn drop(&mut self) {
            if let Err(e) = std::fs::remove_file(&self.0) {
                eprintln!("atrium-dispensatord: unlink {}: {e}", self.0.display());
            }
        }
    }

    fn driver_listener(dir: &str, name: &str, driver_gid: u32) -> std::io::Result<(UnixListener, SocketName)> {
        use std::os::unix::fs::MetadataExt;
        // This host-side bind precedes jaild's own name validation.
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(std::io::Error::other("invalid driver instance name"));
        }
        let md = std::fs::symlink_metadata(dir)?;
        // The commissioned parent is root:<client group> 0750. Only root
        // can publish or replace a name, and the driver cannot traverse it.
        if !md.is_dir() || md.uid() != 0 || md.mode() & 0o7777 != 0o750 || md.gid() == driver_gid {
            return Err(std::io::Error::other(format!("{dir}: expected root:<client group> 0750")));
        }
        let path = Path::new(dir).join(format!("{name}.sock"));
        let listener = atrium_listen::bind_socket(&path, 0o660, Some(0), Some(md.gid()))?;
        Ok((listener, SocketName(path)))
    }

    struct Agent {
        jaild: String,
        state: PathBuf,
        planner: Planner,
        /// (driver, device) -> the procdesc that keeps its jail alive.
        drivers: BTreeMap<(String, String), (OwnedFd, Option<SocketName>)>,
        /// The last failure showing each (service, node), so a service that
        /// is down is logged once, not every reshow.
        show_errors: BTreeMap<(String, String), String>,
        /// Catalog drivers already offered, by (device label, package):
        /// one notice each while this agent runs.
        offered: std::collections::BTreeSet<(String, String)>,
        media: Media,
        session: Session,
        seat: PathBuf,
        /// The media service: what the session is told, and eject requests
        /// from its connection threads (with a byte on `wake` for each).
        shared: Option<Arc<mserver::Shared>>,
        session_shared: Arc<Mutex<Session>>,
        ejects: Option<(mpsc::Receiver<EjectReq>, UnixStream)>,
        ejected_now: Vec<String>,
        /// Whole disks waiting for GEOM to make their partitions, if any.
        settling: Vec<(Instant, String)>,
        /// The Devices list service (§6.10).
        devices: Option<Arc<dserver::Shared>>,
        /// Each stick server's control socket, by partition (§4.8).
        controls: BTreeMap<String, UnixStream>,
        /// Trusted sticks' servers (tessera-encryption.md §7.2a), by
        /// partition: the procdesc, held, keeps the jail.
        stick_servers: BTreeMap<String, OwnedFd>,
        /// Folders of served sticks in app jails.
        grants: Vec<GrantRec>,
        next_grant: u64,
        /// File managers given every stick.
        standing: Vec<Standing>,
        /// Connected network shares, by share-server uid (network-shares.md §6.1).
        shares: BTreeMap<u32, ShareRun>,
        /// The shares a lock ended, for its user's unlock to bring back
        /// (§7, S4): the session user, each share, its address, read-only.
        paused: Option<(String, Vec<(dispensator::share::Share, std::net::Ipv4Addr, bool)>)>,
        /// Shares to connect at login, resolved off the loop's thread: the
        /// session user each was for.
        logins: (mpsc::Sender<(String, dispensator::share::Share, std::net::Ipv4Addr, bool)>, mpsc::Receiver<(String, dispensator::share::Share, std::net::Ipv4Addr, bool)>),
        /// Sealed sticks the kernel has mounted with a key from the session
        /// person's Arca, by partition (tessera-encryption.md §7.2).
        trusted: BTreeMap<String, Trusted>,
        /// Sealed sticks the session holds no key for: shown as Locked.
        locked: std::collections::BTreeSet<String>,
        /// Sealed sticks here that carry a recovery slot (§7.4).
        recoverable: std::collections::BTreeSet<String>,
        /// Locked sticks that are this person's, only older (§8).
        older: BTreeMap<String, Older>,
        /// /dev/tesserakeys, for TKEY_FORMAT and TKEY_DROP (None: no
        /// tessera_fs, so no sealed sticks).
        keyring: Option<std::fs::File>,
    }

    /// A trusted stick: whose key opened it, to record its generation and
    /// drop the key when it goes.
    #[derive(Clone)]
    struct Trusted {
        mnt: String,
        user: String,
        persona: String,
        key_id: [u8; 16],
        /// An older copy opened read-only, as the person verified (§8).
        read_only: bool,
        /// The name it was given at format (Arca's item), if known here.
        label: String,
        /// A backup disk (backup.md §13.1): mounted under BACKUP_ROOT for
        /// horreumd, never served to apps.
        backup: bool,
        /// The volume's uuid (the superblock's).
        uuid: [u8; 16],
    }

    /// A stick of this person's that is older than its key's high-water
    /// mark (§8): Locked, with "Open read-only?".
    #[derive(Clone)]
    struct Older {
        persona: String,
        label: String,
        key_id: [u8; 16],
        uuid: [u8; 16],
        backup: bool,
    }

    /// One connected share: its jail runs while `pd` is held.
    struct ShareRun {
        label: String,
        read_only: bool,
        /// (host, port, path, user): one connection per share.
        key: (String, u16, String, String),
        session_user: String,
        _pd: Option<OwnedFd>,
        /// Its server has logged in and answers: grants may go to it.
        ready: bool,
        /// What it is, to connect it again (unlock, connect at login).
        share: dispensator::share::Share,
        addr: std::net::Ipv4Addr,
    }

    /// A grant: a FUSE mount at `dir` (the stick's server, rooted at the
    /// folder, owned by the app), nullfs'd into `jail` at `dest`.
    struct GrantRec {
        part: String,
        jail: String,
        dir: PathBuf,
        dest: String,
    }

    enum Req {
        Eject(String),
        Grant(atrium_media::Grant),
        Revoke(String),
        AttachAll(Standing),
        /// A checked share and the address it resolved to, once; read-only;
        /// connect it at login from now on.
        Connect(dispensator::share::Share, std::net::Ipv4Addr, bool, bool),
        /// A connected share's "connect at login": asked, or set.
        AtLogin(String, Option<bool>),
        /// Erase a stick and seal it for a persona (§7.1).
        Format(atrium_media::Format),
        /// Open a Locked stick with its recovery code (§7.4).
        Adopt(atrium_media::Adopt),
        /// Open an older copy read-only, once Sigillum verified (§8).
        OpenOlder(String),
        MakeCurrent(String),
        /// Forget an open sealed stick's key, once Sigillum verified (§9).
        Forget(String),
        /// Remove an open sealed stick's recovery code (§7.4).
        RemoveCode(String),
        /// Back up a persona to a backup disk, or stop (backup.md §13.2).
        Backup(atrium_media::Backup, bool),
        /// Keep or read a group's folder names on a backup disk (§15.10).
        BackupNames(atrium_media::BackupNames),
        BackupStore(atrium_media::BackupStore),
    }

    /// The file manager's standing grant (§4.8): every served stick, whole,
    /// in `jail`, as each comes, while the jail runs and `user`'s session
    /// is the active one.
    #[derive(Clone, PartialEq)]
    struct Standing {
        jail: String,
        uid: u32,
        gid: u32,
        user: String,
    }

    /// The one jail `uid`'s processes run in (a per-app uid has one), by
    /// name: none, several, or the host itself is no answer.
    fn jail_of_uid(uid: u32) -> Option<String> {
        let o = std::process::Command::new("ps").args(["-x", "-U", &uid.to_string(), "-o", "jid="]).output().ok()?;
        let mut jids: Vec<u32> = String::from_utf8_lossy(&o.stdout).split_whitespace().filter_map(|j| j.parse().ok()).collect();
        jids.sort_unstable();
        jids.dedup();
        let [jid] = jids[..] else { return None };
        if jid == 0 {
            return None;
        }
        let o = std::process::Command::new("jls").args(["-j", &jid.to_string(), "name"]).output().ok()?;
        let name = String::from_utf8_lossy(&o.stdout).trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    fn primary_gid(uid: u32) -> Option<u32> {
        // SAFETY: `libc::passwd` is a plain C struct initialized before `getpwuid_r` fills it.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0 as libc::c_char; 4096];
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pw`, `buf`, and `out` remain valid for the duration of `getpwuid_r`.
        let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
        (rc == 0 && !out.is_null()).then_some(pw.pw_gid)
    }

    /// Does the installed manifest of `app_id` ask for the capability `cap`
    /// (`removable-files`, `file-picker`)? (portcullisd granted it at
    /// install: a restricted capability is installed only with policy
    /// approval.)
    fn has_cap(apps_dir: &str, app_id: &str, cap: &str) -> bool {
        if app_id.is_empty() || app_id.contains('/') || app_id.starts_with('.') {
            return false;
        }
        let Ok(t) = std::fs::read_to_string(Path::new(apps_dir).join(app_id).join("atrium.toml")) else { return false };
        let Ok(v) = t.parse::<toml::Table>() else { return false };
        v.get("capabilities").and_then(|c| c.get(cap)).and_then(|b| b.as_bool()) == Some(true)
    }

    fn has_removable_files(apps_dir: &str, app_id: &str) -> bool {
        has_cap(apps_dir, app_id, "removable-files")
    }

    type EjectReq = (Req, mpsc::Sender<(u8, String)>);

    /// Is a jail of that name running?
    fn jail_alive(name: &str) -> bool {
        jaild::ffi::jail_id_by_name(name).is_some()
    }

    /// `line` with `fd` attached (SCM_RIGHTS).
    fn send_with_fd(c: &UnixStream, line: &str, fd: i32) -> std::io::Result<()> {
        if line.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty SCM_RIGHTS payload"));
        }
        let mut iov = libc::iovec { iov_base: line.as_ptr() as *mut _, iov_len: line.len() };
        let mut cbuf = [0u64; 8];
        // SAFETY: `CMSG_SPACE` only computes the required buffer size for one `i32` fd.
        let cspace = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) } as usize;
        if cspace > std::mem::size_of_val(&cbuf) {
            return Err(std::io::Error::other("control buffer too small"));
        }
        // SAFETY: a zeroed msghdr is valid; `iov` and `cbuf` outlive the call;
        // `cspace` fits in `cbuf`.
        unsafe {
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            m.msg_control = cbuf.as_mut_ptr().cast();
            m.msg_controllen = cspace as _;
            let h = libc::CMSG_FIRSTHDR(&m);
            if h.is_null() {
                return Err(std::io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*h).cmsg_level = libc::SOL_SOCKET;
            (*h).cmsg_type = libc::SCM_RIGHTS;
            (*h).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(h) as *mut i32, fd);
            if libc::sendmsg(c.as_raw_fd(), &m, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Forced, and by the file system's id rather than its path: a lookup
    /// would ask a wedged FUSE server for its root and hold this daemon
    /// (jaild::ffi::unmount_at).
    /// The first two sectors of /dev/`dev`: the superblock copies.
    fn read_header(dev: &str) -> dispensator::sealed::Header {
        dispensator::sealed::header(&read_sectors(dev))
    }

    /// The first two sectors of /dev/`dev`, or nothing.
    fn read_sectors(dev: &str) -> Vec<u8> {
        use std::io::Read;
        let mut b = vec![0u8; 2 * dispensator::sealed::SECTOR];
        match std::fs::File::open(Path::new("/dev").join(dev)).and_then(|mut f| f.read_exact(&mut b)) {
            Ok(()) => b,
            Err(_) => Vec::new(),
        }
    }

    /// One arcad call as `_dispensator-vk` (sealed.rs): `Ok(answer)` or
    /// `Err(status)`.
    fn vk_call(args: &[&str]) -> Result<String, u8> {
        vk_call_in(args, None)
    }

    /// With `input` (a recovery code) on the child's stdin, not in its
    /// arguments, which any process may read.
    fn vk_call_in(args: &[&str], input: Option<&str>) -> Result<String, u8> {
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        let exe = std::env::current_exe().map_err(|_| 252u8)?;
        let mut child = std::process::Command::new(exe)
            .arg("--arca-vk")
            .args(args)
            .uid(dispensator::sealed::VK_UID)
            .gid(dispensator::sealed::VK_UID)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|_| 252u8)?;
        if let Some(mut w) = child.stdin.take() {
            let _ = writeln!(w, "{}", input.unwrap_or(""));
        }
        let out = child.wait_with_output().map_err(|_| 252u8)?;
        let line = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").to_string();
        // `ok ANSWER`, or a bare `ok` for ops that answer nothing.
        if line == "ok" {
            return Ok(String::new());
        }
        if let Some(a) = line.strip_prefix("ok ") {
            return Ok(a.to_string());
        }
        Err(line.strip_prefix("status ").and_then(|s| s.split(' ').next()?.parse().ok()).unwrap_or(251))
    }

    // tessera/keyring.h: _IOW('K', 2, struct tkey_id), _IOW('K', 4, struct
    // tkey_format) (sys/ioccom.h).
    const fn ioc_in(n: u64, len: u64) -> libc::c_ulong {
        (0x8000_0000u64 | ((len & 0x1fff) << 16) | ((b'K' as u64) << 8) | n) as libc::c_ulong
    }
    #[repr(C)]
    struct TkeyFormat {
        key_id: [u8; 16],
        uuid: [u8; 16],
        total_sectors: u64,
        journal_sectors: u64,
        fd: i32,
        suite: u32,
        hash_alg: u32,
        flags: u32,
        recovery_slot: [u8; 256],
    }
    const _: () = assert!(std::mem::size_of::<TkeyFormat>() == 320);
    const TKEY_FORMAT_RECOVERY: u32 = 1;
    /// keyring.h: a backup disk (TESSERA_FEATURE_BACKUP), only with
    /// TKEY_FORMAT_RECOVERY.
    const TKEY_FORMAT_BACKUP: u32 = 2;
    const TKEY_DROP: libc::c_ulong = ioc_in(2, 16);
    const TKEY_FORMAT: libc::c_ulong = ioc_in(4, 320);

    /// The kernel formats `dev` sealed with the loaded key (§7.1 step 3).
    /// With `recovery`, arcad's slot goes in under the superblock's HMAC.
    fn tkey_format(ring: &std::fs::File, dev: &str, key_id: [u8; 16], uuid: [u8; 16], recovery: Option<&[u8; 256]>, backup: bool) -> std::io::Result<()> {
        let disk = std::fs::OpenOptions::new().read(true).write(true).open(Path::new("/dev").join(dev))?;
        let mut f = TkeyFormat {
            key_id,
            uuid,
            total_sectors: 0,
            journal_sectors: 0,
            fd: disk.as_raw_fd(),
            suite: 0,
            hash_alg: 0,
            flags: if recovery.is_some() { TKEY_FORMAT_RECOVERY } else { 0 } | if backup { TKEY_FORMAT_BACKUP } else { 0 },
            recovery_slot: recovery.copied().unwrap_or([0; 256]),
        };
        // SAFETY: a live #[repr(C)] struct of the size the command encodes.
        if unsafe { libc::ioctl(ring.as_raw_fd(), TKEY_FORMAT, &mut f as *mut TkeyFormat) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// `TESSERA_IOC_CLEAR_RECOVERY = _IO('T', 6)`: IOC_VOID | 'T' << 8 | 6.
    /// keyring.h `struct tessera_ioc_group_adopt`.
    #[repr(C)]
    struct GroupAdopt {
        key_id: [u8; 16],
        group_id: u64,
        suite: u32,
        pad: u32,
        key_uuid: [u8; 16],
    }
    const _: () = assert!(std::mem::size_of::<GroupAdopt>() == 48);
    /// `_IOW('T', 13, struct tessera_ioc_group_adopt)`.
    const TESSERA_IOC_GROUP_ADOPT: libc::c_ulong = 0x8000_0000 | (48 << 16) | ((b'T' as libc::c_ulong) << 8) | 13;
    const TESSERA_IOC_CLEAR_RECOVERY: libc::c_ulong = 0x2000_0000 | ((b'T' as libc::c_ulong) << 8) | 6;
    /// `_IOW('T', 14, uint8_t[256])`: keep a recovery-key slot (B4b).
    const TESSERA_IOC_SET_RK_SLOT: libc::c_ulong = 0x8000_0000 | (256 << 16) | ((b'T' as libc::c_ulong) << 8) | 14;

    fn tkey_drop(ring: &std::fs::File, key_id: [u8; 16]) {
        let mut id = key_id;
        // SAFETY: 16 bytes, the size the command encodes.
        let _ = unsafe { libc::ioctl(ring.as_raw_fd(), TKEY_DROP, id.as_mut_ptr()) };
    }

    /// `mount -t tessera -o nosuid,noexec /dev/<dev> <mnt>`: the kernel
    /// finds the key by the superblock's key id and refuses without it.
    /// A directory root may trust as a mount point's parent: a real
    /// directory (not a link), root's, and writable by nobody else.
    fn root_only_dir(path: &Path, no_read: bool) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path)?;
        let open = if no_read { 0o077 } else { 0o022 };
        if !m.file_type().is_dir() || m.uid() != 0 || m.mode() & open != 0 {
            return Err(std::io::Error::other(format!("{} is not a root-only directory", path.display())));
        }
        Ok(())
    }

    /// The directory backup disks are mounted under: root's, 0700, made if
    /// missing, in a tree no jail is given. Every directory above it must
    /// be root's and writable by nobody else, and it must allow nobody
    /// else in; otherwise it is refused rather than used.
    fn backup_root() -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let root = Path::new(dispensator::sealed::BACKUP_ROOT);
        for up in root.ancestors().skip(1) {
            root_only_dir(up, false)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        root_only_dir(root, true)
    }

    /// A backup disk's own mount point under [`backup_root`]: made 0700 if
    /// missing, and refused unless it is root's real, private, empty
    /// directory (nothing mounted on it, nothing planted in it).
    fn backup_dir(mnt: &str) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(mnt) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        root_only_dir(Path::new(mnt), true)?;
        if std::fs::read_dir(mnt)?.next().is_some() {
            return Err(std::io::Error::other(format!("{mnt} is not empty")));
        }
        Ok(())
    }

    fn mount_tessera(dev: &str, mnt: &str) -> std::io::Result<()> {
        mount_tessera_flags(dev, mnt, 0)
    }

    fn mount_tessera_flags(dev: &str, mnt: &str, extra: libc::c_int) -> std::io::Result<()> {
        use std::ffi::CString;
        let kv = [("fstype", "tessera".to_string()), ("fspath", mnt.to_string()), ("from", format!("/dev/{dev}"))];
        let mut owned = Vec::new();
        for (k, v) in kv {
            owned.push(CString::new(k).unwrap());
            owned.push(CString::new(v).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?);
        }
        let mut iov: Vec<libc::iovec> = owned.iter().map(|c| libc::iovec { iov_base: c.as_ptr() as *mut _, iov_len: c.as_bytes_with_nul().len() }).collect();
        // SAFETY: iov points into `owned`, alive for the call.
        if unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, libc::MNT_NOSUID | libc::MNT_NOEXEC | extra) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn unmount_force(dir: &Path) {
        let _ = jaild::ffi::unmount_at(&dir.to_string_lossy(), libc::MNT_FORCE);
    }

    /// What a statfs of a FUSE mount found, asked off this thread.
    enum Probe {
        Answered(u64, u64),
        /// No answer in time: the server is stopped, wedged or waiting on
        /// the network. Nothing here waits on it.
        Silent,
        NotMounted,
    }

    /// How long the daemon waits for a FUSE server to answer a statfs.
    const PROBE_WAIT: Duration = Duration::from_secs(2);

    /// statfs `mnt` if fusefs is mounted there, on a thread of its own, for
    /// at most PROBE_WAIT. One probe per mount at a time: while one is still
    /// waiting (a wedged server), the next is Silent at once, so threads
    /// never pile up behind one server.
    fn probe(mnt: &str) -> Probe {
        static WAITING: std::sync::OnceLock<Mutex<std::collections::BTreeSet<String>>> = std::sync::OnceLock::new();
        let waiting = WAITING.get_or_init(Default::default);
        if jaild::ffi::fsid_of(mnt).is_none() {
            return Probe::NotMounted;
        }
        if !waiting.lock().unwrap().insert(mnt.to_string()) {
            return Probe::Silent;
        }
        let (tx, rx) = mpsc::channel();
        let m = mnt.to_string();
        let spawned = std::thread::Builder::new().name("statfs".into()).spawn(move || {
            let r = fuse_space(&m);
            WAITING.get().map(|w| w.lock().unwrap().remove(&m));
            let _ = tx.send(r);
        });
        if spawned.is_err() {
            waiting.lock().unwrap().remove(mnt);
            return Probe::Silent;
        }
        match rx.recv_timeout(PROBE_WAIT) {
            Ok(Some((size, free))) => Probe::Answered(size, free),
            Ok(None) => Probe::NotMounted,
            Err(_) => Probe::Silent,
        }
    }

    /// The media service's view of the daemon, for its connection threads.
    struct MediaHost {
        jaild: String,
        session: Arc<Mutex<Session>>,
        registry: String,
        apps_dir: String,
        /// The system policy: which apps the installer put there.
        policy: String,
        tx: Mutex<mpsc::Sender<EjectReq>>,
        wake: Mutex<UnixStream>,
    }

    /// Root, the session's user, or one of that user's session components
    /// (Forum, Curia: the launch registry marks them).
    fn session_allowed(session: &Mutex<Session>, registry: &str, uid: u32) -> bool {
        let Session::Active { user, uid: su, .. } = session.lock().unwrap().clone() else { return uid == 0 };
        if uid == 0 || uid == su {
            return true;
        }
        let Ok(reg) = portcullis_peer::AppRegistry::load(registry) else { return false };
        reg.is_session(uid) && reg.resolve(uid).is_some_and(|(owner, _)| owner == user)
    }

    struct DevicesHost {
        session: Arc<Mutex<Session>>,
        registry: String,
        apps_dir: String,
    }

    impl dserver::Host for DevicesHost {
        /// The session's user and components, and an app of that user whose
        /// manifest holds the restricted `device-list` (Curia's Devices page,
        /// curia.md §3a).
        fn allowed(&self, uid: u32) -> bool {
            if session_allowed(&self.session, &self.registry, uid) {
                return true;
            }
            let Session::Active { user, .. } = self.session.lock().unwrap().clone() else { return false };
            let Ok(reg) = portcullis_peer::AppRegistry::load(&self.registry) else { return false };
            reg.resolve(uid).is_some_and(|(owner, app)| owner == user && has_cap(&self.apps_dir, app, "device-list"))
        }
    }

    impl mserver::Host for MediaHost {
        /// The session's user and components, and the file manager (an app
        /// of that user holding `removable-files`): it lists the sticks it
        /// holds, hears them come and go, and ejects them (scrinium.md §3).
        fn allowed(&self, uid: u32) -> bool {
            session_allowed(&self.session, &self.registry, uid) || self.file_manager(uid).is_some()
        }

        /// horreumd lists and hears the disks too, and does nothing else
        /// here (backup.md §13.3).
        fn watches(&self, uid: u32) -> bool {
            self.allowed(uid) || self.backups(uid) || portcullis_peer::account_uid(dispensator::sealed::HORREUM_ACCOUNT).ok().flatten() == Some(uid)
        }

        /// Settings' Backup pane (backup.md §14.1, B3-M1): Settings' Personal
        /// instance, put there by the installer, may also choose which
        /// persona goes to a backup disk; the person confirms on Sigillum's
        /// sheet. A manifest declaring `backups` is not enough.
        fn backups(&self, uid: u32) -> bool {
            if self.allowed(uid) {
                return true;
            }
            let Session::Active { user, .. } = self.session.lock().unwrap().clone() else { return false };
            let Ok(reg) = portcullis_peer::AppRegistry::load(&self.registry) else { return false };
            let installed = |app: &str| portcullis_policy::installed_by_system(Path::new(&self.policy), Path::new(&self.apps_dir), app);
            horreum::caller::chooses_backups(&reg, uid, Some(&user), &installed)
        }

        fn eject(&self, part: &str) -> (u8, String) {
            self.ask(Req::Eject(part.to_string()))
        }

        fn format(&self, f: &atrium_media::Format) -> (u8, String) {
            self.ask(Req::Format(f.clone()))
        }

        fn adopt(&self, a: &atrium_media::Adopt) -> (u8, String) {
            self.ask(Req::Adopt(a.clone()))
        }

        fn open_older(&self, part: &str) -> (u8, String) {
            self.ask(Req::OpenOlder(part.to_string()))
        }

        fn make_current(&self, part: &str) -> (u8, String) {
            self.ask(Req::MakeCurrent(part.to_string()))
        }

        fn forget(&self, part: &str) -> (u8, String) {
            self.ask(Req::Forget(part.to_string()))
        }

        fn remove_code(&self, part: &str) -> (u8, String) {
            self.ask(Req::RemoveCode(part.to_string()))
        }

        fn backup(&self, b: &atrium_media::Backup, stop: bool) -> (u8, String) {
            self.ask(Req::Backup(b.clone(), stop))
        }

        /// horreumd alone keeps and reads folder names (backup.md §15.10).
        fn backup_names(&self, uid: u32, n: &atrium_media::BackupNames) -> (u8, String) {
            if portcullis_peer::account_uid(dispensator::sealed::HORREUM_ACCOUNT).ok().flatten() != Some(uid) {
                return (mstatus::NOT_ALLOWED, "only Backup keeps folder names".into());
            }
            self.ask(Req::BackupNames(n.clone()))
        }

        fn backup_store(&self, uid: u32, b: &atrium_media::BackupStore) -> (u8, String) {
            if portcullis_peer::account_uid(dispensator::sealed::HORREUM_ACCOUNT).ok().flatten() != Some(uid) {
                return (mstatus::NOT_ALLOWED, "only Backup keeps the passwords' copy".into());
            }
            self.ask(Req::BackupStore(b.clone()))
        }

        fn grant(&self, g: &atrium_media::Grant) -> (u8, String) {
            self.ask(Req::Grant(g.clone()))
        }

        fn revoke(&self, jail: &str) -> (u8, String) {
            self.ask(Req::Revoke(jail.to_string()))
        }

        /// The asker must be an app of the session's user whose manifest
        /// holds `removable-files`, running in exactly one jail.
        fn attach_all(&self, uid: u32) -> (u8, String) {
            let Session::Active { user, .. } = self.session.lock().unwrap().clone() else { return (mstatus::NOT_ALLOWED, "no unlocked session".into()) };
            let Ok(reg) = portcullis_peer::AppRegistry::load(&self.registry) else { return (mstatus::NOT_ALLOWED, "not an app".into()) };
            let Some((owner, app)) = reg.resolve(uid) else { return (mstatus::NOT_ALLOWED, "not an app".into()) };
            if owner != user {
                return (mstatus::NOT_ALLOWED, "not the session's app".into());
            }
            if !has_removable_files(&self.apps_dir, app) {
                return (mstatus::NOT_ALLOWED, format!("{app} does not hold removable-files"));
            }
            let Some(jail) = jail_of_uid(uid) else { return (mstatus::NOT_FOUND, format!("{app} runs in no one jail")) };
            let gid = primary_gid(uid).unwrap_or(uid);
            self.ask(Req::AttachAll(Standing { jail, uid, gid, user }))
        }

        /// The system picker (an app of the session's user holding
        /// `file-picker`) puts the folder the user picked into the jail of
        /// the app it picked for: also an app of that user, in exactly one
        /// jail, not a session component. The grant is the one root makes
        /// (§4.8), at `/media/<part>` in that jail.
        fn picked(&self, uid: u32, p: &atrium_media::Picked) -> (u8, String) {
            let Session::Active { user, .. } = self.session.lock().unwrap().clone() else { return (mstatus::NOT_ALLOWED, "no unlocked session".into()) };
            let Ok(reg) = portcullis_peer::AppRegistry::load(&self.registry) else { return (mstatus::NOT_ALLOWED, "not an app".into()) };
            let Some((owner, app)) = reg.resolve(uid) else { return (mstatus::NOT_ALLOWED, "not an app".into()) };
            if owner != user || !has_cap(&self.apps_dir, app, "file-picker") {
                return (mstatus::NOT_ALLOWED, format!("{app} is not the session's picker"));
            }
            let Some((towner, target)) = reg.resolve(p.app_uid) else { return (mstatus::NOT_FOUND, format!("uid {} is not an app", p.app_uid)) };
            if towner != user || reg.is_session(p.app_uid) {
                return (mstatus::NOT_ALLOWED, format!("{target} is not an app of the session's user"));
            }
            let Some(jail) = jail_of_uid(p.app_uid) else { return (mstatus::NOT_FOUND, format!("{target} runs in no one jail")) };
            let gid = primary_gid(p.app_uid).unwrap_or(p.app_uid);
            eprintln!("atrium-dispensatord: {app} picked {}{} for {target}{}", p.part, p.path, if p.read_only { " (read-only)" } else { "" });
            self.ask(Req::Grant(atrium_media::Grant { part: p.part.clone(), path: p.path.clone(), jail, uid: p.app_uid, gid, read_only: p.read_only }))
        }

        /// The file manager connects a share it saved in Arca. The host is
        /// resolved here, once: the share server dials that address only.
        fn connect(&self, uid: u32, c: &atrium_media::Connect) -> (u8, String) {
            let Some(app) = self.file_manager(uid) else { return (mstatus::NOT_ALLOWED, "only the session's file manager connects shares".into()) };
            let sh = match dispensator::share::check(proto_of(c.proto), &c.host, c.port, &c.path, &c.user, &c.fingerprint) {
                Ok(s) => s,
                Err(e) => return (mstatus::MALFORMED, e),
            };
            let addr = match resolve(&sh.host, sh.port) {
                Ok(a) => a,
                Err(e) => return (mstatus::NOT_FOUND, e),
            };
            eprintln!("atrium-dispensatord: {app} connects {}://{}@{}:{}{} ({addr})", sh.proto.name(), sh.user, sh.host, sh.port, sh.path);
            self.ask(Req::Connect(sh, addr, c.read_only, c.at_login))
        }

        fn at_login(&self, uid: u32, a: &atrium_media::AtLogin) -> (u8, String) {
            if self.file_manager(uid).is_none() {
                return (mstatus::NOT_ALLOWED, "only the session's file manager connects shares".into());
            }
            self.ask(Req::AtLogin(a.part.clone(), a.on))
        }

        /// A server's host key fingerprint, from a share server in its own
        /// jail that connects, prints it and stops before anything secret.
        /// Runs on this connection's thread: it waits on the network.
        fn learn(&self, uid: u32, l: &atrium_media::Learn) -> (u8, String) {
            if self.file_manager(uid).is_none() {
                return (mstatus::NOT_ALLOWED, "only the session's file manager connects shares".into());
            }
            if !dispensator::share::valid_host(&l.host) || l.port == 0 {
                return (mstatus::MALFORMED, "not a host and port".into());
            }
            let addr = match resolve(&l.host, l.port) {
                Ok(a) => a,
                Err(e) => return (mstatus::NOT_FOUND, e),
            };
            match learn_key(&self.jaild, proto_of(l.proto), &l.host, addr, l.port) {
                Ok(fp) => (mstatus::OK, fp),
                Err(e) => (mstatus::FAILED, e),
            }
        }

        /// Root's own open, on the session's mount: no link followed, no
        /// directory, nothing above the stick (no `..`, checked before).
        fn open(&self, mountpoint: &str, o: &atrium_media::Open) -> Result<std::fs::File, (u8, String)> {
            use std::os::unix::fs::OpenOptionsExt;
            let path = format!("{mountpoint}{}", o.path);
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(o.write)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .map_err(|e| (if e.kind() == std::io::ErrorKind::NotFound { mstatus::NOT_FOUND } else { mstatus::FAILED }, format!("{}: {e}", o.path)))?;
            match f.metadata() {
                Ok(m) if m.is_file() => {}
                _ => return Err((mstatus::MALFORMED, format!("{} is not a file", o.path))),
            }
            // Blocking again for the app.
            // SAFETY: fcntl on our own open descriptor.
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFL, 0) };
            eprintln!("atrium-dispensatord: open {}{} handed over{}", o.part, o.path, if o.write { " (write)" } else { "" });
            Ok(f)
        }
    }

    impl MediaHost {
        /// `uid`'s app id, when it is an app of the session's user holding
        /// `removable-files` (the file manager).
        fn file_manager(&self, uid: u32) -> Option<String> {
            let Session::Active { user, .. } = self.session.lock().unwrap().clone() else { return None };
            let reg = portcullis_peer::AppRegistry::load(&self.registry).ok()?;
            let (owner, app) = reg.resolve(uid)?;
            (owner == user && has_removable_files(&self.apps_dir, app)).then(|| app.to_string())
        }

        /// Hand `r` to the daemon's loop and wait for its answer.
        fn ask(&self, r: Req) -> (u8, String) {
            use std::io::Write;
            let (rtx, rrx) = mpsc::channel();
            if self.tx.lock().unwrap().send((r, rtx)).is_err() {
                return (mstatus::FAILED, "dispensatord is shutting down".into());
            }
            let _ = self.wake.lock().unwrap().write_all(&[1]);
            rrx.recv_timeout(Duration::from_secs(60)).unwrap_or((mstatus::FAILED, "no answer".into()))
        }
    }

    /// The one IPv4 address a share's host names now (§4.3: resolved once).
    fn resolve(host: &str, port: u16) -> Result<std::net::Ipv4Addr, String> {
        use std::net::ToSocketAddrs;
        let addrs = (host, port).to_socket_addrs().map_err(|e| format!("{host}: {e}"))?;
        addrs
            .filter_map(|a| match a.ip() {
                std::net::IpAddr::V4(v4) => Some(v4),
                _ => None,
            })
            .find(|a| dispensator::share::dialable(*a))
            .ok_or_else(|| format!("{host} has no address a share may use"))
    }

    /// A share server's jail: the share server binary and libraries,
    /// Arca's socket, a routed vnet that reaches `addr:port` only, the
    /// share-server system call profile, and (to serve) FUSE from jaild.
    fn share_request(uid: u32, proto: dispensator::share::Proto, addr: std::net::Ipv4Addr, port: u16, argv: Vec<String>, fuse: Option<FuseServe>) -> Result<CreateJailRequest, String> {
        use dispensator::share::{jail_name, JAIL_ROOT};
        use jaild::protocol::{NetDest, NetGrants};
        let name = jail_name(uid);
        let root = format!("{JAIL_ROOT}/{name}");
        std::fs::create_dir_all(&root).map_err(|e| format!("{root}: {e}"))?;
        let ro = |p: &str| MountSpec { noexec: false, source: p.into(), dest: p.into(), kind: MountKind::RoNullfs, size_mb: None, owner: None };
        let mut mounts: Vec<MountSpec> = proto.ro_mounts().iter().map(|d| ro(d)).collect();
        mounts.push(MountSpec { noexec: false, source: "/atrium/sockets/arca".into(), dest: "/atrium/sockets/arca".into(), kind: MountKind::RwNullfs, size_mb: None, owner: None });
        let id = portcullis_identity::for_app(&format!("org.atrium.share.{uid}")).map_err(|e| format!("host identity: {e}"))?;
        let grants = NetGrants {
            app_key: portcullis_identity::consent_key(&name),
            outbound_any: false,
            outbound: vec![NetDest { cidr: format!("{addr}/32"), port: Some(port), udp: false }],
            peers: vec![],
            inbound: vec![],
            // The server is handed the address (share::argv): no DNS.
            no_resolver: true,
            tag: None,
            // A share server serves its share through FUSE, never a port.
            listen: vec![],
        };
        let stdio = fuse.is_none();
        Ok(CreateJailRequest {
            class: None,
            devices: vec![],
            name: name.clone(),
            path: root,
            children_max: 0,
            mounts,
            devfs_ruleset: 22,
            network: NetworkConfig::Routed { mac: id.mac.clone(), grants: Some(grants), fib: None },
            exec: Some(ExecSpec { cwd: None, groups: vec![], path: proto.exec().into(), argv, env: vec![], uid, gid: uid, stdio, listen: Vec::new(), ready: false }),
            rctl: None,
            hostname: Some(name),
            hostid: Some(id.hostid),
            hostuuid: Some(id.hostuuid.clone()),
            // The WebDAV server locks the password it holds for the session.
            allow_mlock: true,
            allow_tessera_keys: false,
            allow_tessera_backup: false,
            allow_vmm: false,
            syscall_profile: Some("share-server".into()),
            devfs_grant: None,
            devfs_grants: vec![],
            fuse,
        })
    }

    /// The learning uid: one past the share range's busiest end, so it never
    /// collides with a connected share's label (it has none: Arca gives it
    /// nothing).
    const LEARN_UID: u32 = dispensator::share::UID_LAST;

    fn proto_of(p: atrium_media::ShareProto) -> dispensator::share::Proto {
        match p {
            atrium_media::ShareProto::Sftp => dispensator::share::Proto::Sftp,
            atrium_media::ShareProto::Webdav => dispensator::share::Proto::Webdav,
            atrium_media::ShareProto::Smb => dispensator::share::Proto::Smb,
        }
    }

    /// `--learn` in a jail: what the server showed, from its stdout.
    fn learn_key(jaild: &str, proto: dispensator::share::Proto, host: &str, addr: std::net::Ipv4Addr, port: u16) -> Result<String, String> {
        use std::io::Read;
        use std::os::fd::AsFd;
        remove_share_jail(jaild, LEARN_UID);
        let req = share_request(LEARN_UID, proto, addr, port, dispensator::share::learn_argv(proto, host, addr, port), None)?;
        let (mut rd, wr) = UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
        let null = std::fs::File::open("/dev/null").map_err(|e| e.to_string())?;
        let err = std::io::stderr();
        let sent = Client::connect(jaild).and_then(|mut c| c.send_with_fds(&Request::CreateJail(req), &[null.as_fd(), wr.as_fd(), err.as_fd()], 1));
        drop(wr);
        let pd = match sent {
            // SAFETY: jaild handed us the procdesc; owned once, here.
            Ok((Response::JailCreated(_), fds)) => fds.first().map(|&fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            Ok((other, _)) => return Err(format!("jaild: {other:?}")),
            Err(e) => return Err(format!("jaild: {e}")),
        };
        let _ = rd.set_read_timeout(Some(Duration::from_secs(40)));
        let mut out = Vec::new();
        let _ = rd.by_ref().take(4096).read_to_end(&mut out);
        drop(pd);
        remove_share_jail(jaild, LEARN_UID);
        let out = String::from_utf8_lossy(&out);
        if let Some(why) = dispensator::share::learn_refusal(&out) {
            return Err(format!("refused: {why}"));
        }
        dispensator::share::parse_learned(proto, &out).ok_or_else(|| match proto {
            dispensator::share::Proto::Sftp => "the server showed no SSH host key".into(),
            dispensator::share::Proto::Webdav => "the server showed no TLS certificate".into(),
            dispensator::share::Proto::Smb => "the server didn't answer as SMB".into(),
        })
    }

    /// End a share jail and take down the nullfs mounts it was created with
    /// (jaild unmounts the jail's devfs and FUSE mount, not these).
    /// Trusted sticks' servers ([stick_servers] in jaild's policy).
    const STICK_EXEC: &str = "/usr/local/bin/atrium-capsa-local";
    /// What its jail mounts: the binary and the libraries it links.
    const STICK_MOUNTS: &[&str] = &["/lib", "/libexec", "/usr/lib", "/usr/local/bin"];
    /// Where their FUSE mounts go: root's alone; grants are mounts of
    /// their own.
    const STICKS_DIR: &str = "/media/.sticks";

    fn stick_jail(part: &str) -> String {
        format!("system-stick-{part}")
    }

    fn stick_mountpoint(part: &str) -> String {
        format!("{STICKS_DIR}/{part}")
    }

    /// The persona an app's uid runs in, as the launch registry binds it
    /// (personas.md §3): a named persona's, or Personal's (also for a uid
    /// the registry doesn't know).
    fn persona_of_uid(uid: u32) -> String {
        portcullis_peer::AppRegistry::load(portcullis_peer::DEFAULT_REGISTRY)
            .ok()
            .and_then(|r| r.persona(uid).flatten().map(String::from))
            .unwrap_or_else(|| "personal".into())
    }

    fn remove_share_jail(jaild: &str, uid: u32) {
        let name = dispensator::share::jail_name(uid);
        let _ = Client::connect(jaild).and_then(|mut c| c.send(&Request::RemoveJail { jid: None, name: Some(name.clone()) }));
        let root = format!("{}/{name}", dispensator::share::JAIL_ROOT);
        unmount_force(Path::new(&format!("{root}/atrium/sockets/arca")));
        for d in dispensator::share::ALL_RO_MOUNTS.iter().rev().chain(["/dev"].iter()) {
            unmount_force(Path::new(&format!("{root}{d}")));
        }
    }

    fn append_registry(line: &str) -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).create(true).open(dispensator::share::REGISTRY)?;
        f.write_all(format!("{line}\n").as_bytes())
    }

    impl Agent {
        /// Labels a previous run left live: none of their servers runs now.
        fn retire_stale_shares(&mut self) {
            let t = std::fs::read_to_string(dispensator::share::REGISTRY).unwrap_or_default();
            let mut live = std::collections::BTreeSet::new();
            for l in t.lines() {
                let mut f = l.split_ascii_whitespace();
                let Some(uid) = f.next().and_then(|u| u.parse::<u32>().ok()) else { continue };
                if f.next() == Some("retired") {
                    live.remove(&uid);
                } else {
                    live.insert(uid);
                }
            }
            for uid in &live {
                let _ = append_registry(&dispensator::share::retired_line(*uid));
            }
            // And every share jail still standing, labelled or not (a
            // registry cleared at boot, a daemon killed mid-connect).
            let standing = (dispensator::share::UID_FIRST..=dispensator::share::UID_LAST).filter(|u| jail_alive(&dispensator::share::jail_name(*u)));
            let all: std::collections::BTreeSet<u32> = live.into_iter().chain(standing).collect();
            for uid in all {
                remove_share_jail(&self.jaild, uid);
                unmount_force(Path::new(&dispensator::share::mountpoint(uid)));
            }
        }

        /// Grants a previous run left (it was killed): their nullfs in apps'
        /// jails, then the FUSE mounts under /media/.grants. Nothing serves
        /// them any more, so none is looked up, only unmounted by id.
        fn sweep_orphan_grants(&mut self) {
            const TOP: &str = "/media/.grants/";
            let table = jaild::ffi::mount_table();
            for m in table.iter().rev().filter(|m| m.from.starts_with(TOP)) {
                // <JAIL_ROOT>/<jail>/<dest>: tell jaild, so its record goes too.
                let jailed = m.on.strip_prefix(dispensator::share::JAIL_ROOT).and_then(|r| r.strip_prefix('/')).and_then(|r| r.split_once('/'));
                if let Some((jail, dest)) = jailed {
                    let d = Request::DetachMount(jaild::protocol::DetachMountRequest { jail_name: jail.into(), dest: format!("/{dest}"), force: true });
                    let _ = Client::connect(&self.jaild).and_then(|mut c| c.send(&d));
                }
                let _ = jaild::ffi::unmount_at(&m.on, libc::MNT_FORCE);
            }
            for m in table.iter().rev().filter(|m| m.on.starts_with(TOP)) {
                let _ = jaild::ffi::unmount_at(&m.on, libc::MNT_FORCE);
                let _ = std::fs::remove_dir(&m.on);
                eprintln!("atrium-dispensatord: an earlier run's grant {} ended", m.on);
            }
        }

        fn connect_share(&mut self, sh: dispensator::share::Share, addr: std::net::Ipv4Addr, read_only: bool) -> (u8, String) {
            use dispensator::share as sr;
            let Session::Active { user, uid: suid, gid: sgid } = self.session.clone() else { return (mstatus::NOT_ALLOWED, "no unlocked session".into()) };
            let key = (format!("{}:{}", sh.proto.name(), sh.host), sh.port, sh.path.clone(), sh.user.clone());
            if let Some((uid, _)) = self.shares.iter().find(|(_, r)| r.key == key) {
                return (mstatus::OK, sr::part(*uid));
            }
            // The learning uid is never a share's.
            let mut used: std::collections::BTreeSet<u32> = self.shares.keys().copied().collect();
            used.insert(LEARN_UID);
            let Some(uid) = sr::free_uid(&used) else { return (mstatus::BUSY, "too many shares connected".into()) };
            if let Err(e) = append_registry(&sr::registry_line(uid, &user, &sh)) {
                return (mstatus::FAILED, format!("share registry: {e}"));
            }
            let mnt = sr::mountpoint(uid);
            let fuse = FuseServe { device: String::new(), mountpoint: mnt.clone(), read_only, control: true, root_dir: String::new(), disk: false };
            let req = match share_request(uid, sh.proto, addr, sh.port, sr::argv(&sh, addr, suid, sgid, read_only), Some(fuse)) {
                Ok(r) => r,
                Err(e) => {
                    let _ = append_registry(&sr::retired_line(uid));
                    return (mstatus::FAILED, e);
                }
            };
            // Its folders are granted as a stick's are: on a control socket.
            let (ours, theirs) = match UnixStream::pair() {
                Ok(p) => p,
                Err(e) => {
                    let _ = append_registry(&sr::retired_line(uid));
                    return (mstatus::FAILED, format!("socketpair: {e}"));
                }
            };
            let sent = {
                use std::os::fd::AsFd;
                Client::connect(&self.jaild).and_then(|mut c| c.send_with_fds(&Request::CreateJail(req), &[theirs.as_fd()], 1)).map(|(r, fds)| (r, fds.first().copied()))
            };
            drop(theirs);
            match sent {
                Ok((Response::JailCreated(r), fd)) => {
                    eprintln!("atrium-dispensatord: share {} -> {} (jid {}, pid {})", sr::part(uid), sr::jail_name(uid), r.jid, r.pid);
                    self.controls.insert(sr::part(uid), ours);
                    // SAFETY: jaild just passed us this procdesc; held, it keeps the jail.
                    let pd = fd.map(|raw| unsafe { OwnedFd::from_raw_fd(raw) });
                    let label = format!("{}@{}:{}", sh.user, sh.host, sh.path);
                    self.shares.insert(uid, ShareRun { label, read_only, key, session_user: user, _pd: pd, ready: false, share: sh, addr });
                    self.publish();
                    // The file manager's standing grant takes it once its
                    // server answers (reap_shares), not now: a grant waits on
                    // the server, which is still logging in.
                    (mstatus::OK, sr::part(uid))
                }
                other => {
                    let _ = append_registry(&sr::retired_line(uid));
                    unmount_force(Path::new(&mnt));
                    (mstatus::FAILED, format!("jaild: {other:?}"))
                }
            }
        }

        /// The user disconnected: unmount (refused while a file is open, as
        /// for a stick), then end the server and its label.
        fn disconnect_share(&mut self, uid: u32) -> (u8, String) {
            let part = dispensator::share::part(uid);
            if !self.shares.contains_key(&uid) {
                return (mstatus::NOT_FOUND, format!("{part} is not connected"));
            }
            let mnt = dispensator::share::mountpoint(uid);
            // A server that doesn't answer would hold the unmount (FUSE_DESTROY
            // waits for it): end it first, nothing of it is left to save.
            if matches!(probe(&mnt), Probe::Silent) {
                eprintln!("atrium-dispensatord: {part}: its server doesn't answer: ended");
                self.stop_share(uid);
                self.ejected_now.push(part.clone());
                self.publish();
                return (mstatus::OK, format!("{part} disconnected (its server wasn't answering)"));
            }
            if let Err(e) = jaild::ffi::unmount_at(&mnt, 0) {
                if e.raw_os_error() == Some(libc::EBUSY) {
                    return (mstatus::BUSY, format!("{mnt} is busy: close the files open on it first"));
                }
            }
            self.stop_share(uid);
            self.ejected_now.push(part.clone());
            self.publish();
            (mstatus::OK, format!("{part} disconnected"))
        }

        /// dispensatord's list of shares to connect at login (D8).
        fn at_login_file(&self) -> PathBuf {
            self.state.with_extension("shares")
        }

        fn set_at_login(&self, sh: &dispensator::share::Share, read_only: bool, on: bool) -> bool {
            let Session::Active { user, .. } = &self.session else { return false };
            let f = self.at_login_file();
            let old = std::fs::read_to_string(&f).unwrap_or_default();
            let new = dispensator::share::at_login_set(&old, user, sh, read_only, on);
            let tmp = f.with_extension("shares.tmp");
            if std::fs::write(&tmp, new).and_then(|_| std::fs::rename(&tmp, &f)).is_err() {
                eprintln!("atrium-dispensatord: {}: can't write", f.display());
                return false;
            }
            eprintln!("atrium-dispensatord: {}://{}@{}{}: connect at login {}", sh.proto.name(), sh.user, sh.host, sh.path, if on { "on" } else { "off" });
            true
        }

        fn at_login(&mut self, part: &str, on: Option<bool>) -> (u8, String) {
            let Some(r) = dispensator::share::uid_of_part(part).and_then(|u| self.shares.get(&u)) else { return (mstatus::NOT_FOUND, format!("{part} is not connected")) };
            let (sh, ro) = (r.share.clone(), r.read_only);
            if let Some(on) = on {
                if !self.set_at_login(&sh, ro, on) {
                    return (mstatus::FAILED, "couldn't save it".into());
                }
            }
            let Session::Active { user, .. } = &self.session else { return (mstatus::NOT_ALLOWED, "no unlocked session".into()) };
            let has = dispensator::share::at_login_has(&std::fs::read_to_string(self.at_login_file()).unwrap_or_default(), user, &sh);
            (mstatus::OK, if has { "on" } else { "off" }.into())
        }

        /// Resolve `user`'s login shares off this thread (DNS may wait);
        /// each connects once resolved, if `user` is still the one at the
        /// seat (take_logins).
        fn connect_at_login(&self, user: String) {
            let list = dispensator::share::at_login_for(&std::fs::read_to_string(self.at_login_file()).unwrap_or_default(), &user);
            if list.is_empty() {
                return;
            }
            let tx = self.logins.0.clone();
            std::thread::spawn(move || {
                for (sh, ro) in list {
                    match resolve(&sh.host, sh.port) {
                        Ok(addr) => {
                            let _ = tx.send((user.clone(), sh, addr, ro));
                        }
                        Err(e) => eprintln!("atrium-dispensatord: at login: {e}"),
                    }
                }
            });
        }

        fn take_logins(&mut self) {
            while let Ok((who, sh, addr, ro)) = self.logins.1.try_recv() {
                if !matches!(&self.session, Session::Active { user, .. } if *user == who) {
                    continue;
                }
                let (st, m) = self.connect_share(sh, addr, ro);
                eprintln!("atrium-dispensatord: at login: {m} ({st})");
            }
        }

        fn stop_share(&mut self, uid: u32) {
            if self.shares.remove(&uid).is_none() {
                return;
            }
            let part = dispensator::share::part(uid);
            let name = dispensator::share::jail_name(uid);
            let mnt = dispensator::share::mountpoint(uid);
            // A live server hears its grants end first (FUSE_DESTROY); one
            // that doesn't answer is ended first, so no unmount waits on it.
            if matches!(probe(&mnt), Probe::Silent) {
                remove_share_jail(&self.jaild, uid);
                self.end_grants(|g| g.part == part);
            } else {
                self.end_grants(|g| g.part == part);
                remove_share_jail(&self.jaild, uid);
            }
            self.controls.remove(&part);
            unmount_force(Path::new(&mnt));
            let _ = append_registry(&dispensator::share::retired_line(uid));
            eprintln!("atrium-dispensatord: {name} removed");
        }

        /// A share server that exited (wrong password, server gone, a
        /// changed host key) takes its share with it.
        fn reap_shares(&mut self) {
            // Gone: its process exited (the procdesc says so at once, even if
            // the jail lingers) or its jail is gone.
            let exited = |r: &ShareRun| {
                r._pd.as_ref().is_some_and(|pd| {
                    let mut p = libc::pollfd { fd: pd.as_raw_fd(), events: libc::POLLHUP, revents: 0 };
                    // SAFETY: one valid pollfd, no wait.
                    (unsafe { libc::poll(&mut p, 1, 0) }) > 0 && p.revents & libc::POLLHUP != 0
                })
            };
            let dead: Vec<u32> = self.shares.iter().filter(|(u, r)| exited(r) || !jail_alive(&dispensator::share::jail_name(**u))).map(|(u, _)| *u).collect();
            for uid in &dead {
                eprintln!("atrium-dispensatord: {} ended", dispensator::share::part(*uid));
                self.stop_share(*uid);
            }
            if !dead.is_empty() {
                self.publish();
            }
            // Servers that have logged in since: now they take grants.
            let waiting: Vec<u32> = self.shares.iter().filter(|(_, r)| !r.ready).map(|(u, _)| *u).collect();
            let mut now_ready = false;
            for uid in waiting {
                if let Probe::Answered(..) = probe(&dispensator::share::mountpoint(uid)) {
                    if let Some(r) = self.shares.get_mut(&uid) {
                        r.ready = true;
                        now_ready = true;
                    }
                }
            }
            if now_ready {
                self.sync_standing();
                self.publish();
            }
        }
    }

    pub fn serve(rules: Rules, jaild: String, state: PathBuf, seat: PathBuf, media_socket: PathBuf, devices_socket: PathBuf) -> ExitCode {
        let reshow = rules.services.values().map(|s| s.reshow_secs).min().unwrap_or(2);
        let reshow = Duration::from_secs(reshow.into());
        eprintln!(
            "atrium-dispensatord: {} rules, {} drivers, {} services",
            rules.rules.len(),
            rules.drivers.len(),
            rules.services.len()
        );
        let wants_media = rules.drivers.values().any(|d| d.fuse_mount.is_some());
        let mut a = Agent {
            jaild,
            state,
            planner: Planner::new(rules).with_catalog(
                std::env::var_os("OPIFEX_DEVICES_IDX").map(PathBuf::from).unwrap_or_else(|| dispensator::catalog::IDX.into())),
            drivers: BTreeMap::new(),
            show_errors: BTreeMap::new(),
            offered: Default::default(),
            media: Media::default(),
            session: Session::None,
            seat,
            shared: None,
            session_shared: Arc::new(Mutex::new(Session::None)),
            ejects: None,
            ejected_now: Vec::new(),
            settling: Vec::new(),
            devices: None,
            controls: BTreeMap::new(),
            stick_servers: BTreeMap::new(),
            grants: Vec::new(),
            next_grant: 0,
            standing: Vec::new(),
            shares: BTreeMap::new(),
            paused: None,
            logins: mpsc::channel(),
            trusted: BTreeMap::new(),
            locked: Default::default(),
            recoverable: Default::default(),
            older: Default::default(),
            keyring: std::fs::OpenOptions::new().read(true).write(true).open("/dev/tesserakeys").ok(),
        };
        a.retire_stale_shares();
        a.sweep_orphan_grants();
        a.session = a.read_session();
        *a.session_shared.lock().unwrap() = a.session.clone();
        if wants_media {
            a.start_media_service(&media_socket);
        }
        a.start_devices_service(&devices_socket);
        // Started inside a session (a restart ended its shares): the
        // ones its user asked for at login come back.
        if let Session::Active { user, .. } = a.session.clone() {
            a.connect_at_login(user);
        }
        eprintln!("atrium-dispensatord: session {:?}", a.session);
        loop {
            // Listen first, then enumerate, so nothing falls between.
            let w = match DeviceWatcher::open() {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("atrium-dispensatord: devd: {e}; retrying in 5 s");
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            match std::process::Command::new("devinfo").arg("-v").output() {
                Ok(o) if o.status.success() => {
                    let ops = a.planner.devinfo(&String::from_utf8_lossy(&o.stdout));
                    a.run(ops);
                }
                other => eprintln!("atrium-dispensatord: devinfo -v: {other:?}"),
            }
            let ops = a.planner.usb_present(&usb_dumps());
            a.run(ops);
            let dev: Vec<String> = std::fs::read_dir("/dev").map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect()).unwrap_or_default();
            let ops = a.planner.disks_present(dev.iter().map(String::as_str));
            a.run(ops);
            match w.recv_room() {
                Ok(n) => eprintln!("atrium-dispensatord: devd events: {n} bytes of receive buffer"),
                Err(e) => eprintln!("atrium-dispensatord: devd events: SO_RCVBUF: {e}"),
            }
            a.serve(&w, reshow);
            eprintln!("atrium-dispensatord: devd connection lost; reconnecting");
        }
    }

    /// Every USB device's descriptors as `usbconfig` prints them: USB
    /// interfaces no kernel driver claimed are not in `devinfo -v`.
    fn usb_dumps() -> Vec<(String, String)> {
        let run = |args: &[&str]| {
            std::process::Command::new("usbconfig").args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        };
        let Some(list) = run(&[]) else { return Vec::new() };
        dispensator::plan::parse_usbconfig_list(&list)
            .into_iter()
            .filter_map(|u| run(&["-d", &u, "dump_device_desc", "dump_curr_config_desc"]).map(|t| (u, t)))
            .collect()
    }

    /// A service socket: in a directory of its own, so it can be mounted
    /// into Forum's jail; any local user may connect, the service checks who.
    fn socket_listener(path: &Path) -> Option<UnixListener> {
        use std::os::unix::fs::PermissionsExt;
        let dir = path.parent()?;
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_file(path);
        match UnixListener::bind(path) {
            Ok(l) => {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666));
                Some(l)
            }
            Err(e) => {
                eprintln!("atrium-dispensatord: socket {}: {e}", path.display());
                None
            }
        }
    }

    /// Size and free space of a mount, if it is a live fusefs mount.
    fn fuse_space(mnt: &str) -> Option<(u64, u64)> {
        let c = std::ffi::CString::new(mnt).ok()?;
        // SAFETY: a zeroed statfs is a valid out-parameter.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: a valid path and out-parameter.
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // SAFETY: `f_fstypename` is NUL-terminated by the kernel on `statfs` success.
        let ty = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
        // SAFETY: `f_mntonname` is NUL-terminated by the kernel on `statfs` success.
        let on = unsafe { std::ffi::CStr::from_ptr(st.f_mntonname.as_ptr()) };
        // A FUSE server's mount, or a trusted stick's (the kernel's tessera).
        (matches!(ty.to_bytes(), b"fusefs" | b"tessera") && on.to_bytes() == mnt.as_bytes())
            .then(|| (st.f_blocks.saturating_mul(st.f_bsize), (st.f_bavail.max(0) as u64).saturating_mul(st.f_bsize)))
    }

    /// A user name to (uid, gid), from the password database.
    fn lookup_user(name: &str) -> Option<(u32, u32)> {
        let c = std::ffi::CString::new(name).ok()?;
        // SAFETY: `libc::passwd` is a plain C struct initialized before `getpwnam_r` fills it.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0 as libc::c_char; 4096];
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `c` is NUL-terminated; `pw`, `buf`, and `out` remain valid across `getpwnam_r`.
        let rc = unsafe { libc::getpwnam_r(c.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
        (rc == 0 && !out.is_null()).then_some((pw.pw_uid, pw.pw_gid))
    }

    impl Agent {
        fn read_session(&self) -> Session {
            dispensator::media::read_session(&self.seat, lookup_user)
        }

        /// Re-read the session; on a change, make the media servers follow.
        fn follow_session(&mut self) {
            let s = self.read_session();
            if s != self.session {
                eprintln!("atrium-dispensatord: session {:?} -> {:?}", self.session, s);
                let was = std::mem::replace(&mut self.session, s);
                *self.session_shared.lock().unwrap() = self.session.clone();
                // A lock, logout or user switch ends every share (§7). A
                // lock remembers them, for its user's unlock.
                let keep = match &self.session { Session::Active { user, .. } => Some(user.clone()), _ => None };
                if let Session::Locked { user } = &self.session {
                    let mine: Vec<_> = self.shares.values().filter(|r| &r.session_user == user).map(|r| (r.share.clone(), r.addr, r.read_only)).collect();
                    if !mine.is_empty() {
                        self.paused = Some((user.clone(), mine));
                    }
                }
                let gone: Vec<u32> = self.shares.iter().filter(|(_, r)| Some(&r.session_user) != keep.as_ref()).map(|(u, _)| *u).collect();
                for uid in gone {
                    self.stop_share(uid);
                }
                match (&was, &self.session) {
                    // Unlocked: the shares the lock ended come back, each
                    // through its own identity check and login (D7).
                    (Session::Locked { user: a }, Session::Active { user: b, .. }) if a == b => {
                        if let Some((who, list)) = self.paused.take().filter(|(w, _)| w == b) {
                            for (sh, addr, ro) in list {
                                let (st, m) = self.connect_share(sh, addr, ro);
                                eprintln!("atrium-dispensatord: unlock: {who}'s share back: {m} ({st})");
                            }
                        }
                    }
                    // A login (or this daemon starting in a session): the
                    // shares the user asked for at login (D8).
                    (_, Session::Active { user, .. }) => {
                        self.paused = None;
                        self.connect_at_login(user.clone());
                    }
                    (_, Session::Locked { .. }) => {}
                    _ => self.paused = None,
                }
                let acts = self.media.sync(&self.session);
                self.act(acts);
                self.publish();
            }
        }

        fn act(&mut self, acts: Vec<Act>) {
            for a in acts {
                match a {
                    Act::Start { driver, device, vars, nodes, label } => {
                        let inst: Vars = vars.iter().filter(|(k, _)| k.as_str() == "part").map(|(k, v)| (k.clone(), v.clone())).collect();
                        self.stop(&driver, &device, &inst);
                        self.start(&driver, &device, &vars, &nodes, &label);
                    }
                    Act::Stop { driver, device, vars } => self.stop(&driver, &device, &vars),
                }
            }
        }

        fn start_media_service(&mut self, sock: &Path) {
            let Some(l) = socket_listener(sock) else { return };
            let Ok((wake_rd, wake_wr)) = UnixStream::pair() else { return };
            let _ = wake_rd.set_nonblocking(true);
            let (tx, rx) = mpsc::channel();
            let host = MediaHost {
                jaild: self.jaild.clone(),
                session: self.session_shared.clone(),
                registry: portcullis_peer::DEFAULT_REGISTRY.into(),
                apps_dir: std::env::var("DISPENSATOR_APPS_DIR").unwrap_or_else(|_| "/var/lib/atrium/apps".into()),
                policy: std::env::var("DISPENSATOR_POLICY").unwrap_or_else(|_| portcullis_policy::SYSTEM_PATH.into()),
                tx: Mutex::new(tx),
                wake: Mutex::new(wake_wr),
            };
            let shared = mserver::Shared::new(Box::new(host));
            let sh = shared.clone();
            std::thread::spawn(move || {
                for c in l.incoming() {
                    let Ok(c) = c else { continue };
                    let Ok((uid, _)) = portcullis_peer::uid_gid(c.as_raw_fd()) else { continue };
                    let sh = sh.clone();
                    std::thread::spawn(move || {
                        if let Ok(conn) = aqueduct::Connection::wrap(c) {
                            let _ = mserver::serve(conn, uid, sh);
                        }
                    });
                }
            });
            eprintln!("atrium-dispensatord: media service on {}", sock.display());
            self.shared = Some(shared);
            self.ejects = Some((rx, wake_rd));
        }

        fn start_devices_service(&mut self, sock: &Path) {
            let Some(l) = socket_listener(sock) else { return };
            let host = DevicesHost {
                session: self.session_shared.clone(),
                registry: portcullis_peer::DEFAULT_REGISTRY.into(),
                apps_dir: std::env::var("DISPENSATOR_APPS_DIR").unwrap_or_else(|_| "/var/lib/atrium/apps".into()),
            };
            let shared = dserver::Shared::new(Box::new(host));
            let sh = shared.clone();
            std::thread::spawn(move || {
                for c in l.incoming() {
                    let Ok(c) = c else { continue };
                    let Ok((uid, _)) = portcullis_peer::uid_gid(c.as_raw_fd()) else { continue };
                    let sh = sh.clone();
                    std::thread::spawn(move || {
                        if let Ok(conn) = aqueduct::Connection::wrap(c) {
                            let _ = dserver::serve(conn, uid, sh);
                        }
                    });
                }
            });
            eprintln!("atrium-dispensatord: device list on {}", sock.display());
            self.devices = Some(shared);
        }

        /// Tell the device list what is present and who has it.
        fn publish_devices(&self) {
            let Some(shared) = &self.devices else { return };
            let served: Vec<&str> = self.media.served().collect();
            shared.update(self.planner.inventory(|driver, device| self.drivers.contains_key(&(driver.to_string(), device.to_string())) || served.contains(&device)));
        }

        /// Tell the media service what is served now.
        fn publish(&mut self) {
            let Some(shared) = self.shared.clone() else { return };
            let parts: Vec<String> = self.media.served().map(String::from).collect();
            let mut vols = Vec::new();
            for part in parts {
                let Some(mnt) = self.mount_of(&part) else { continue };
                // A server that exited (not FAT, say) leaves no live mount.
                // A server that doesn't answer leaves its size unknown (0),
                // and never holds this loop.
                let (size_bytes, free_bytes) = match probe(&mnt) {
                    Probe::Answered(size, free) => (size, free),
                    Probe::Silent => (0, 0),
                    Probe::NotMounted => continue,
                };
                let read_only = self.media.driver_of(&part).and_then(|d| self.planner.rules().drivers.get(d)).is_some_and(|d| d.fuse_read_only);
                let persona = self.trusted.get(&part).map(|t| t.persona.clone()).unwrap_or_default();
                let label = self.trusted.get(&part).map(|t| t.label.clone()).unwrap_or_default();
                let read_only = read_only || self.trusted.get(&part).is_some_and(|t| t.read_only);
                let older = self.trusted.get(&part).is_some_and(|t| t.read_only);
                // Whether a recovery code would still open it, for "Forget this stick's key".
                let recovery = self.recoverable.contains(&part);
                // A backup disk's place is horreumd's: shown for Eject and
                // the Backup pane, with no path.
                let backup = self.trusted.get(&part).is_some_and(|t| t.backup);
                let mountpoint = if backup { String::new() } else { mnt };
                // horreumd names a backup disk by its uuid in the kernel's calls.
                let uuid = self.trusted.get(&part).filter(|t| t.backup).map(|t| dispensator::sealed::hex(&t.uuid)).unwrap_or_default();
                vols.push(Volume { part, mountpoint, size_bytes, free_bytes, read_only, label, persona, locked: false, recovery, older, backup, uuid });
            }
            for part in self.locked.iter().filter(|p| self.media.served().any(|s| s == p.as_str())) {
                let recovery = self.recoverable.contains(part);
                let (older, persona, label, backup) = self.older.get(part).map_or((false, String::new(), String::new(), false), |o| (true, o.persona.clone(), o.label.clone(), o.backup));
                vols.push(Volume { part: part.clone(), mountpoint: String::new(), size_bytes: 0, free_bytes: 0, read_only: true, label, persona, locked: true, recovery, older, backup, uuid: String::new() });
            }
            // A share's server answers only once it has logged in, so it is
            // never statfs'd here (that would wait on the network): its
            // size is the file manager's to ask. Only a ready share is
            // shown: before that the file manager has no grant of it, and
            // opening it there would find nothing.
            for (uid, r) in self.shares.iter().filter(|(_, r)| r.ready) {
                vols.push(Volume {
                    part: dispensator::share::part(*uid),
                    mountpoint: dispensator::share::mountpoint(*uid),
                    size_bytes: 0,
                    free_bytes: 0,
                    read_only: r.read_only,
                    label: r.label.clone(),
                    persona: String::new(),
                    locked: false,
                    recovery: false,
                    older: false,
                    backup: false,
                    uuid: String::new(),
                });
            }
            shared.update(vols, &std::mem::take(&mut self.ejected_now));
        }

        /// Eject requests the connection threads handed over.
        fn take_ejects(&mut self) {
            use std::io::Read;
            let mut reqs = Vec::new();
            if let Some((rx, wake)) = &mut self.ejects {
                let mut b = [0u8; 64];
                while matches!(wake.read(&mut b), Ok(n) if n > 0) {}
                while let Ok(r) = rx.try_recv() {
                    reqs.push(r);
                }
            }
            for (r, reply) in reqs {
                let a = match r {
                    Req::Eject(part) => self.eject(&part),
                    Req::Format(f) => self.format(&f),
                    Req::Adopt(a) => self.adopt(&a),
                    Req::OpenOlder(p) => self.open_older(&p),
                    Req::MakeCurrent(p) => self.make_current(&p),
                    Req::Forget(p) => self.forget(&p),
                    Req::RemoveCode(p) => self.remove_code(&p),
                    Req::Backup(b, stop) => self.backup(&b, stop),
                    Req::BackupNames(n) => self.backup_names(&n),
                    Req::BackupStore(b) => self.backup_store(&b),
                    Req::Grant(g) => self.grant(&g),
                    Req::Revoke(jail) => {
                        self.standing.retain(|s| s.jail != jail);
                        let n = self.end_grants(|g| g.jail == jail);
                        (mstatus::OK, format!("{n} grants into {jail} ended"))
                    }
                    Req::AttachAll(s) => self.attach_all(s),
                    Req::Connect(sh, addr, ro, at_login) => {
                        let r = self.connect_share(sh.clone(), addr, ro);
                        if r.0 == mstatus::OK && at_login {
                            self.set_at_login(&sh, ro, true);
                        }
                        r
                    }
                    Req::AtLogin(part, on) => self.at_login(&part, on),
                };
                let _ = reply.send(a);
            }
        }

        /// Put a folder of a served stick into an app's jail (§4.8): a new
        /// FUSE mount of the stick's own server, rooted there, owned by the
        /// app, nullfs'd in by jaild.
        fn grant(&mut self, g: &atrium_media::Grant) -> (u8, String) {
            use std::io::BufRead;
            if !matches!(self.session, Session::Active { .. }) {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            }
            if dispensator::share::uid_of_part(&g.part).and_then(|u| self.shares.get(&u)).is_some_and(|r| !r.ready) {
                return (mstatus::BUSY, format!("{} is still connecting", g.part));
            }
            let Some(ctl) = self.controls.get(&g.part) else { return (mstatus::NOT_FOUND, format!("{} has no server taking grants", g.part)) };
            if !jail_alive(&g.jail) {
                return (mstatus::NOT_FOUND, format!("no jail {}", g.jail));
            }
            let dest = format!("/media/{}", g.part);
            if self.grants.iter().any(|x| x.jail == g.jail && x.dest == dest) {
                return (mstatus::BUSY, format!("{} already has {dest}", g.jail));
            }
            // A persona's stick goes only to that persona's instances
            // (personas.md §5.1).
            if let Some(t) = self.trusted.get(&g.part) {
                let theirs = persona_of_uid(g.uid);
                if theirs != t.persona {
                    return (mstatus::NOT_ALLOWED, format!("{} is {}'s stick; uid {} runs in {theirs}", g.part, t.persona, g.uid));
                }
            }
            let read_only = g.read_only
                || self.trusted.get(&g.part).is_some_and(|t| t.read_only)
                || self.media.driver_of(&g.part).and_then(|d| self.planner.rules().drivers.get(d)).is_some_and(|d| d.fuse_read_only)
                || dispensator::share::uid_of_part(&g.part).and_then(|u| self.shares.get(&u)).is_some_and(|r| r.read_only);
            let top = Path::new("/media/.grants");
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::create_dir_all(top);
                let _ = std::fs::set_permissions(top, std::fs::Permissions::from_mode(0o711));
            }
            self.next_grant += 1;
            let dir = top.join(self.next_grant.to_string());
            let _ = std::fs::create_dir(&dir);
            let fail = |dir: &Path, m: String| {
                unmount_force(dir);
                let _ = std::fs::remove_dir(dir);
                eprintln!("atrium-dispensatord: grant {} {} -> {}: {m}", g.part, g.path, g.jail);
                (mstatus::FAILED, m)
            };
            let fuse = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/fuse") {
                Ok(f) => f,
                Err(e) => return fail(&dir, format!("/dev/fuse: {e}")),
            };
            if let Err(e) = jaild::ffi::fusefs_mount(&dir.to_string_lossy(), fuse.as_raw_fd(), read_only, &format!("capsa-grant:{}", g.part)) {
                return fail(&dir, format!("mount fusefs: {e}"));
            }
            let line = format!("mount {} {} {} {}\n", g.uid, g.gid, u8::from(read_only), g.path);
            if let Err(e) = send_with_fd(ctl, &line, fuse.as_raw_fd()) {
                // Close our /dev/fuse first: unmounting a FUSE mount whose
                // device is still open and never answered INIT waits forever.
                drop(fuse);
                return fail(&dir, format!("the server: {e}"));
            }
            drop(fuse);
            let mut reply = String::new();
            let read = ctl.try_clone().and_then(|c| {
                c.set_read_timeout(Some(Duration::from_secs(10)))?;
                std::io::BufReader::new(c).read_line(&mut reply)
            });
            match read {
                Ok(_) if reply.trim_end() == "ok" => {}
                Ok(_) => return fail(&dir, reply.trim_end().trim_start_matches("error ").to_string()),
                Err(e) => return fail(&dir, format!("the server: {e}")),
            }
            let attach = Request::AttachMount(jaild::protocol::AttachMountRequest {
                jail_name: g.jail.clone(),
                source: dir.to_string_lossy().into_owned(),
                dest: dest.clone(),
                mount_kind: MountKind::RwNullfs,
                size_mb: None,
            });
            match Client::connect(&self.jaild).and_then(|mut c| c.send(&attach)) {
                Ok((Response::Ok, _)) => {}
                Ok((other, _)) => return fail(&dir, format!("jaild: {other:?}")),
                Err(e) => return fail(&dir, format!("jaild: {e}")),
            }
            eprintln!("atrium-dispensatord: grant {}{} -> {} at {dest} (uid {}{})", g.part, g.path, g.jail, g.uid, if read_only { ", ro" } else { "" });
            self.grants.push(GrantRec { part: g.part.clone(), jail: g.jail.clone(), dir, dest: dest.clone() });
            (mstatus::OK, dest)
        }

        /// A file manager asks for every stick: now and each that comes.
        fn attach_all(&mut self, s: Standing) -> (u8, String) {
            if !jail_alive(&s.jail) {
                return (mstatus::NOT_FOUND, format!("no jail {}", s.jail));
            }
            let jail = s.jail.clone();
            if !self.standing.contains(&s) {
                self.standing.push(s);
            }
            let n = self.sync_standing();
            let have = self.grants.iter().filter(|g| g.jail == jail).count();
            (mstatus::OK, format!("{have} sticks in {jail} ({n} new); more as they come"))
        }

        /// Give each standing file manager every served stick it lacks;
        /// forget those whose jail went or whose user's session is not the
        /// active one. Grants are made only while the session is unlocked
        /// (`grant` checks), so a lock ends them and an unlock brings them
        /// back to the same jail.
        fn sync_standing(&mut self) -> usize {
            let user = match &self.session {
                Session::Active { user, .. } => Some(user.clone()),
                _ => None,
            };
            let locked_same = |s: &Standing| matches!(&self.session, Session::Locked { user } if *user == s.user);
            let keep: Vec<Standing> = self.standing.iter().filter(|s| jail_alive(&s.jail) && (user.as_deref() == Some(s.user.as_str()) || locked_same(s))).cloned().collect();
            self.standing = keep;
            if user.is_none() {
                return 0;
            }
            let mut made = 0;
            let parts: Vec<String> = self.controls.keys().filter(|p| !dispensator::share::uid_of_part(p).and_then(|u| self.shares.get(&u)).is_some_and(|r| !r.ready)).cloned().collect();
            for s in self.standing.clone() {
                for part in &parts {
                    let dest = format!("/media/{part}");
                    if self.grants.iter().any(|g| g.jail == s.jail && g.dest == dest) {
                        continue;
                    }
                    if self.trusted.get(part).is_some_and(|t| t.persona != persona_of_uid(s.uid)) {
                        continue;
                    }
                    let g = atrium_media::Grant { part: part.clone(), path: "/".into(), jail: s.jail.clone(), uid: s.uid, gid: s.gid, read_only: false };
                    if self.grant(&g).0 == mstatus::OK {
                        made += 1;
                    }
                }
            }
            made
        }

        /// End the grants `f` picks: out of the jail, then the mount.
        fn end_grants(&mut self, f: impl Fn(&GrantRec) -> bool) -> usize {
            let (gone, keep): (Vec<GrantRec>, Vec<GrantRec>) = std::mem::take(&mut self.grants).into_iter().partition(|g| f(g));
            self.grants = keep;
            for g in &gone {
                if jail_alive(&g.jail) {
                    let d = Request::DetachMount(jaild::protocol::DetachMountRequest { jail_name: g.jail.clone(), dest: g.dest.clone(), force: true });
                    let _ = Client::connect(&self.jaild).and_then(|mut c| c.send(&d));
                }
                unmount_force(&g.dir);
                let _ = std::fs::remove_dir(&g.dir);
                eprintln!("atrium-dispensatord: grant {} -> {} ended", g.part, g.jail);
            }
            gone.len()
        }

        fn mountpoint(&self, device: &str) -> Option<String> {
            let d = self.planner.rules().drivers.get(self.media.driver_of(device)?)?;
            dispensator::rules::fill(d.fuse_mount.as_deref()?, &[("part", Some(device.to_string()))])
        }

        /// Where a sealed volume is to be mounted: a backup disk under
        /// BACKUP_ROOT (made root-only first), anything else at its
        /// driver's place. None when neither can be had.
        fn place_for(&self, device: &str, backup: bool, uuid: &[u8; 16]) -> Option<String> {
            if !backup {
                return self.mountpoint(device);
            }
            let mnt = dispensator::sealed::backup_mountpoint(uuid);
            match backup_root().and_then(|()| backup_dir(&mnt)) {
                Ok(()) => Some(mnt),
                Err(e) => {
                    eprintln!("atrium-dispensatord: {device}: a backup disk, but {}: {e}", dispensator::sealed::BACKUP_ROOT);
                    None
                }
            }
        }

        /// Where `device` is mounted now: a backup disk's own place, or
        /// its driver's.
        fn mount_of(&self, device: &str) -> Option<String> {
            match self.trusted.get(device) {
                Some(t) if t.backup => Some(t.mnt.clone()),
                _ => self.mountpoint(device),
            }
        }

        /// Unmount without force first: a file still open fails the eject
        /// instead of losing what the program has not written yet. Then the
        /// server stops (its final writes are done) and stays down until the
        /// stick is unplugged.
        fn eject(&mut self, device: &str) -> (u8, String) {
            if let Some(uid) = dispensator::share::uid_of_part(device) {
                return self.disconnect_share(uid);
            }
            let Some(mnt) = self.mount_of(device) else { return (mstatus::NOT_FOUND, format!("{device} is not mounted")) };
            // A stick's server that doesn't answer would hold the unmount:
            // refuse, rather than wait on it (unplugging ends it for good).
            if matches!(probe(&mnt), Probe::Silent) {
                return (mstatus::FAILED, format!("{device}'s server isn't answering: unplug the stick"));
            }
            // A trusted stick's server holds its folder open: it goes first,
            // and comes back if the stick turns out to be busy.
            let trusted = self.trusted.contains_key(device);
            if trusted {
                self.stop_stick_server(device);
            }
            if let Err(e) = jaild::ffi::unmount_at(&mnt, 0) {
                if e.raw_os_error() == Some(libc::EBUSY) {
                    if trusted {
                        self.serve_trusted(device);
                        self.sync_standing();
                    }
                    return (mstatus::BUSY, format!("{mnt} is busy: close the files open on it first"));
                }
                if e.raw_os_error() != Some(libc::EINVAL) {
                    return (mstatus::FAILED, format!("unmount {mnt}: {e}"));
                }
            }
            self.end_grants(|g| g.part == device);
            let (_, acts) = self.media.eject(device, &self.session);
            self.act(acts);
            self.ejected_now.push(device.to_string());
            self.publish();
            eprintln!("atrium-dispensatord: {device} ejected");
            (mstatus::OK, format!("{device} ejected; it can be unplugged"))
        }

        fn serve(&mut self, w: &DeviceWatcher, reshow: Duration) {
            let mut last = Instant::now();
            loop {
                let mut p = [
                    libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: self.ejects.as_ref().map_or(-1, |(_, w)| w.as_raw_fd()), events: libc::POLLIN, revents: 0 },
                ];
                let wait = if self.settling.is_empty() { reshow } else { Duration::from_millis(500).min(reshow) };
                let wait_ms = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
                // SAFETY: `p` has two valid `pollfd` entries (a negative fd is ignored).
                let r = unsafe { libc::poll(p.as_mut_ptr(), 2, wait_ms) };
                if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return;
                }
                if r > 0 && p[1].revents != 0 {
                    self.take_ejects();
                }
                let now = Instant::now();
                let due: Vec<String> = self.settling.iter().filter(|(t, _)| *t <= now).map(|(_, d)| d.clone()).collect();
                self.settling.retain(|(t, _)| *t > now);
                for d in due {
                    let ops = self.planner.settle(&d);
                    self.run(ops);
                }
                if r > 0 && p[0].revents != 0 {
                    match w.recv_line() {
                        Ok(line) => {
                            let ops = self.planner.line(&line);
                            self.run(ops);
                        }
                        Err(_) => return,
                    }
                }
                if last.elapsed() >= reshow {
                    last = Instant::now();
                    // devd drops events for a slow reader: /dev is the truth.
                    let dev: Vec<String> = std::fs::read_dir("/dev").map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect()).unwrap_or_default();
                    let ops = self.planner.reconcile_disks(dev.iter().map(String::as_str));
                    self.run(ops);
                    // A grant lasts as long as its app's jail (one shot).
                    self.end_grants(|g| !jail_alive(&g.jail));
                    self.follow_session();
                    self.take_logins();
                    self.reap_shares();
                    self.sync_standing();
                    self.publish();
                    self.publish_devices();
                    let mut ops = Vec::new();
                    for s in self.planner.rules().services.keys() {
                        ops.extend(self.planner.service_nodes(s).map(|n| Op::Show { service: s.clone(), node: n.to_string() }));
                    }
                    self.run(ops);
                }
            }
        }

        /// A driver for a device nobody drives is in the catalog: one Praeco
        /// notice (as a system poster: praecod's PRAECO_SYSTEM_POSTERS names
        /// uid 0). Installing it is an administrator's (opifex.md §8.2).
        fn offer(&mut self, device: &str, label: &str, package: &str) {
            eprintln!("atrium-dispensatord: {device} ({label}): the catalog has a driver, {package}");
            if !self.offered.insert((label.to_string(), package.to_string())) {
                return;
            }
            let sock = std::env::var_os("PRAECO_SOCKET").map(PathBuf::from).unwrap_or_else(|| "/var/run/atrium/praecod.sock".into());
            let body = format!("A device you connected ({label}) has no driver here. The catalog has one, {package}; \
                                an administrator can install it with: opifex get {package}");
            if let Err(e) = praeco::client::post(&sock, praeco::proto::urgency::NORMAL, "A driver is available", &body) {
                eprintln!("atrium-dispensatord: praecod: {e}");
            }
        }

        fn run(&mut self, ops: Vec<Op>) {
            let changed = ops.iter().any(|o| !matches!(o, Op::Show { .. }));
            for op in ops {
                match op {
                    Op::Show { service, node } => self.show(&service, &node),
                    Op::StartDriver { driver, device, vars, nodes, label } if self.is_media(&driver) => {
                        let acts = self.media.add(&driver, &device, vars, nodes, label, &self.session);
                        self.act(acts);
                    }
                    Op::StopDriver { driver, device, .. } if self.media.has(&driver, &device) => {
                        // The disk is gone: its grants end and its mount
                        // goes by force, as after an eject, before the
                        // server does (nothing of it is left to save).
                        if let Some(mnt) = self.mount_of(&device) {
                            self.end_grants(|g| g.part == device);
                            let _ = jaild::ffi::unmount_at(&mnt, libc::MNT_FORCE);
                        }
                        let acts = self.media.remove(&driver, &device);
                        self.act(acts);
                    }
                    Op::StartDriver { driver, device, vars, nodes, label } => {
                        let inst: Vars = vars.iter().filter(|(k, _)| dispensator::rules::INSTANCE_VARS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
                        self.stop(&driver, &device, &inst);
                        self.start(&driver, &device, &vars, &nodes, &label);
                    }
                    Op::DetachKernel { ugen, interface } => Self::detach_kernel(&ugen, interface),
                    Op::StopDriver { driver, device, vars } => self.stop(&driver, &device, &vars),
                    Op::Log(m) => eprintln!("atrium-dispensatord: {m}"),
                    Op::DriverAvailable { device, label, package } => self.offer(&device, &label, &package),
                    Op::Settle { disk } => self.settling.push((Instant::now() + Duration::from_millis(1500), disk)),
                }
            }
            if changed {
                self.publish_devices();
                let tmp = self.state.with_extension("tmp");
                if std::fs::write(&tmp, self.planner.state()).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.state);
                }
            }
        }

        fn is_media(&self, driver: &str) -> bool {
            self.planner.rules().drivers.get(driver).is_some_and(|d| d.fuse_mount.is_some())
        }

        fn show(&mut self, service: &str, node: &str) {
            let Some(s) = self.planner.rules().services.get(service) else { return };
            let dev = Path::new(&s.devfs).to_path_buf();
            let key = (service.to_string(), node.to_string());
            // Already visible there (a hidden node does not resolve), or no
            // host node at all (unplugged meanwhile): nothing to do.
            if dev.join(node).exists() || !Path::new("/dev").join(node).exists() {
                self.show_errors.remove(&key);
                return;
            }
            let out = std::process::Command::new("devfs")
                .args(["-m", &s.devfs, "rule", "apply", "path", node, "unhide"])
                .output();
            let err = match out {
                Ok(o) if o.status.success() => None,
                Ok(o) => Some(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => Some(e.to_string()),
            };
            match err {
                None => {
                    self.show_errors.remove(&key);
                    eprintln!("atrium-dispensatord: {node} shown to {service}");
                }
                Some(e) => {
                    if self.show_errors.get(&key) != Some(&e) {
                        eprintln!("atrium-dispensatord: show {node} to {service}: {e} (is {service} running?)");
                        self.show_errors.insert(key, e);
                    }
                }
            }
        }

        fn request(p: &JailPlan) -> CreateJailRequest {
            let ro = |m: &str| MountSpec { noexec: false,
                source: m.to_string(),
                dest: m.trim_start_matches('/').to_string(),
                kind: MountKind::RoNullfs,
                size_mb: None,
                owner: None,
            };
            CreateJailRequest {
                class: None,
                devices: vec![],
                rctl: None,
                name: p.name.clone(),
                path: p.path.clone(),
                children_max: 0,
                devfs_ruleset: p.devfs_ruleset,
                network: NetworkConfig::Disable,
                mounts: p.mounts_ro.iter().map(|m| ro(m)).collect(),
                exec: Some(ExecSpec { cwd: None, groups: vec![], path: p.exec.clone(), argv: p.argv.clone(), env: vec![], uid: p.uid, gid: p.gid, stdio: false, listen: Vec::new(), ready: false }),
                hostname: None,
                hostid: None,
                hostuuid: None,
                allow_mlock: false,
                allow_tessera_keys: false,
                allow_tessera_backup: false,
                allow_vmm: false,
                syscall_profile: Some(p.sysfil.clone()),
                devfs_grant: p.devfs_grants.first().cloned(),
                devfs_grants: p.devfs_grants.iter().skip(1).cloned().collect(),
                fuse: p.fuse.as_ref().map(|(device, mountpoint, read_only)| FuseServe {
                    device: device.clone(),
                    mountpoint: mountpoint.clone(),
                    read_only: *read_only,
                    control: p.argv.windows(2).any(|w| w == ["--control-fd", "5"]),
                    root_dir: String::new(),
                    disk: false,
                }),
            }
        }

        /// Unmount what an earlier run left: jaild's exec path does not
        /// record create-time mounts, and a driver jail ended by a restart
        /// of this daemon (closing its procdesc) leaves them.
        fn unmount_all<'a>(path: &str, mounts: impl IntoIterator<Item = &'a String>) {
            for m in mounts {
                let target = Path::new(path).join(m.trim_start_matches('/'));
                // Failure (not mounted) is expected and ignored.
                let _ = jaild::ffi::unmount_at(&target.to_string_lossy(), 0);
            }
        }

        /// The planner checked `ugen` (`ugenB.A`); the interface is a number.
        fn detach_kernel(ugen: &str, interface: u8) {
            let out = std::process::Command::new("usbconfig")
                .args(["-d", ugen, "-i", &interface.to_string(), "detach_kernel_driver"])
                .output();
            match out {
                Ok(o) if o.status.success() => eprintln!("atrium-dispensatord: {ugen}:{interface}: kernel driver detached"),
                Ok(o) => eprintln!("atrium-dispensatord: {ugen}:{interface}: detach_kernel_driver: {}", String::from_utf8_lossy(&o.stderr).trim()),
                Err(e) => eprintln!("atrium-dispensatord: usbconfig: {e}"),
            }
        }

        fn start(&mut self, driver: &str, device: &str, vars: &Vars, nodes: &[String], label: &str) {
            let node = nodes.join(",");
            let Some(d) = self.planner.rules().drivers.get(driver) else { return };
            let Some(p) = plan(d, vars, nodes) else {
                eprintln!("atrium-dispensatord: {driver}: {device}: a template has no value");
                return;
            };
            Self::unmount_all(&p.path, p.mounts_ro.iter().chain(&p.listen_dir));
            // GEOM's CREATE can come a moment before devfs has the node
            // (jaild waits out its taste when it opens it).
            if let Some((dev, ..)) = &p.fuse {
                let node = Path::new("/dev").join(dev);
                for _ in 0..20 {
                    if node.exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            // A sealed stick is the kernel's to mount, with the session
            // person's key, or nobody's (§7.2): never a FUSE server's.
            if let Some((dev, mnt, _)) = &p.fuse {
                if let dispensator::sealed::Header::Sealed { key_id, uuid, recovery, backup } = read_header(dev) {
                    if recovery {
                        self.recoverable.insert(device.to_string());
                    } else {
                        self.recoverable.remove(device);
                    }
                    self.start_sealed(device, dev, mnt, key_id, uuid, backup);
                    return;
                }
            }
            // A stick's server takes grants on fd 5, a socket to us (§4.8).
            let mut req = Self::request(&p);
            let mut publication = None;
            // The disk goes to jaild already open, so waiting out GEOM's
            // taste holds this loop, not jaild's (device-assignment.md §4.6).
            let disk = match req.fuse.as_mut().filter(|f| !f.device.is_empty() && f.root_dir.is_empty()) {
                Some(f) => match open_disk(&format!("/dev/{}", f.device), !f.read_only) {
                    Ok(d) => {
                        f.disk = true;
                        Some(d)
                    }
                    Err(e) => {
                        eprintln!("atrium-dispensatord: {}: open /dev/{device}: {e}", p.name);
                        return;
                    }
                },
                None => None,
            };
            let sent = if let Some(dir) = &p.listen_dir {
                use std::os::fd::AsFd;
                let (listener, name) = match driver_listener(dir, &p.name, p.gid) {
                    Ok(pair) => pair,
                    Err(e) => {
                        eprintln!("atrium-dispensatord: {}: bind listener: {e}", p.name);
                        return;
                    }
                };
                // jaild checks the inherited fd's bound name against this
                // mount. DAC denies the driver all pathname access to it.
                req.mounts.push(MountSpec {
                    source: dir.clone(), dest: dir.trim_start_matches('/').into(), kind: MountKind::RwNullfs,
                    noexec: false, size_mb: None, owner: None,
                });
                let Some(exec) = &mut req.exec else {
                    eprintln!("atrium-dispensatord: {}: no driver exec for its listener", p.name);
                    return;
                };
                exec.listen.push(name.0.to_string_lossy().into_owned());
                publication = Some(name);
                Client::connect(&self.jaild)
                    .and_then(|mut c| c.send_with_fds(&Request::CreateJail(req), &[listener.as_fd()], 1))
                    .map(|(resp, fds)| (resp, fds.first().copied()))
            } else if req.fuse.as_ref().is_some_and(|f| f.control) {
                match UnixStream::pair() {
                    Ok((ours, theirs)) => {
                        use std::os::fd::AsFd;
                        let fds: Vec<_> = disk.iter().map(|d| d.as_fd()).chain([theirs.as_fd()]).collect();
                        let r = Client::connect(&self.jaild).and_then(|mut c| c.send_with_fds(&Request::CreateJail(req), &fds, 1));
                        if matches!(r, Ok((Response::JailCreated(_), _))) {
                            self.controls.insert(device.to_string(), ours);
                        }
                        r.map(|(resp, fds)| (resp, fds.first().copied()))
                    }
                    Err(e) => Err(e),
                }
            } else if let Some(d) = &disk {
                use std::os::fd::AsFd;
                Client::connect(&self.jaild)
                    .and_then(|mut c| c.send_with_fds(&Request::CreateJail(req), &[d.as_fd()], 1))
                    .map(|(resp, fds)| (resp, fds.first().copied()))
            } else {
                Client::connect(&self.jaild).and_then(|mut c| c.send(&Request::CreateJail(req)))
            };
            drop(disk);
            match sent {
                Ok((Response::JailCreated(r), fd)) => {
                    eprintln!(
                        "atrium-dispensatord: {device} ({label}) -> {} via {node} (jid {}, pid {})",
                        p.name, r.jid, r.pid
                    );
                    if let Some(raw) = fd {
                        // SAFETY: jaild just passed us this procdesc and we own
                        // it; holding it keeps the driver's persist=0 jail alive.
                        self.drivers.insert((driver.to_string(), device.to_string()), (unsafe { OwnedFd::from_raw_fd(raw) }, publication));
                    }
                }
                Ok((other, _)) => eprintln!("atrium-dispensatord: {}: jaild: {other:?}", p.name),
                Err(e) => eprintln!("atrium-dispensatord: {}: jaild: {e}", p.name),
            }
        }

        /// A sealed stick in an unlocked session: arcad finds the person's
        /// key (any persona) and loads it; the kernel mounts it. No key:
        /// Locked, and nothing on the stick is read further.
        fn start_sealed(&mut self, device: &str, dev: &str, mnt: &str, key_id: [u8; 16], uuid: [u8; 16], backup: bool) {
            use dispensator::sealed::{arca, hex};
            // A backup disk is mounted where no app or picker looks.
            let backup_mnt;
            let mnt = if backup {
                let Some(m) = self.place_for(device, true, &uuid) else {
                    self.locked.insert(device.to_string());
                    return;
                };
                backup_mnt = m;
                backup_mnt.as_str()
            } else {
                mnt
            };
            self.locked.remove(device);
            self.older.remove(device);
            let Session::Active { user, .. } = self.session.clone() else { return };
            if self.keyring.is_none() {
                eprintln!("atrium-dispensatord: {device}: a sealed stick, but no Tessera keyring here; Locked");
                self.locked.insert(device.to_string());
                return;
            }
            match vk_call(&["find", &user, &hex(&key_id), &hex(&uuid)]) {
                Ok(answer) => {
                    let (persona, label) = dispensator::sealed::find_answer(&answer);
                    let _ = std::fs::create_dir_all(mnt);
                    match mount_tessera(dev, mnt) {
                        Ok(()) => {
                            eprintln!("atrium-dispensatord: {device}: sealed {} of {user}/{persona}, mounted at {mnt}", if backup { "backup disk" } else { "stick" });
                            if backup {
                                // The copies of its people's folder keys
                                // (backup.md §13.2), for each unlocked persona.
                                match vk_call(&["gk-load", &user, &hex(&uuid)]) {
                                    Ok(n) => eprintln!("atrium-dispensatord: {device}: {n} persona key(s) loaded for the backup disk"),
                                    Err(st) => eprintln!("atrium-dispensatord: {device}: arcad loaded no persona keys for the backup disk ({st})"),
                                }
                            }
                            self.trusted.insert(device.to_string(), Trusted { mnt: mnt.to_string(), user, persona, key_id, read_only: false, label, backup, uuid });
                            self.serve_trusted(device);
                        }
                        Err(e) => {
                            // The key is this person's, but the stick doesn't
                            // open under it (damaged, or an old copy): Locked.
                            if e.raw_os_error() == Some(libc::ESTALE) {
                                eprintln!("atrium-dispensatord: {device}: an older copy of {user}/{persona}'s stick (below its high-water mark); Locked");
                            } else {
                                eprintln!("atrium-dispensatord: {device}: the kernel refused the sealed stick: {e}; Locked");
                            }
                            if let Some(r) = &self.keyring {
                                tkey_drop(r, key_id);
                            }
                            if e.raw_os_error() == Some(libc::ESTALE) {
                                self.older.insert(device.to_string(), Older { persona, key_id, uuid, label, backup });
                            }
                            self.locked.insert(device.to_string());
                        }
                    }
                }
                Err(st) if st == arca::LOCKED => eprintln!("atrium-dispensatord: {device}: {user}'s Arca is locked; waiting"),
                Err(st) => {
                    eprintln!("atrium-dispensatord: {device}: a sealed stick {user} holds no key for (arcad {st}); Locked");
                    self.locked.insert(device.to_string());
                }
            }
        }

        /// Start a trusted stick's server (§7.2a), so its folders can be
        /// granted to apps like any stick's: a jail as the stick's person,
        /// handed only the stick's mount (by jaild, as a descriptor), whose
        /// FUSE mount sits out of the way and whose control socket takes
        /// grants.
        fn serve_trusted(&mut self, device: &str) {
            use dispensator::share::JAIL_ROOT;
            use std::os::fd::AsFd;
            let Some(t) = self.trusted.get(device) else { return };
            let Session::Active { user, uid, gid } = self.session.clone() else { return };
            // A backup disk's folders are never granted (backup.md §13.1).
            if t.backup || user != t.user || self.stick_servers.contains_key(device) {
                return;
            }
            let read_only = t.read_only;
            let name = stick_jail(device);
            let root = format!("{JAIL_ROOT}/{name}");
            let fail = |m: String| eprintln!("atrium-dispensatord: {device}: no server for grants: {m}");
            if let Err(e) = std::fs::create_dir_all(&root) {
                return fail(format!("{root}: {e}"));
            }
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::create_dir_all(STICKS_DIR);
                let _ = std::fs::set_permissions(STICKS_DIR, std::fs::Permissions::from_mode(0o700));
            }
            let mnt = stick_mountpoint(device);
            unmount_force(Path::new(&mnt));
            if jaild::ffi::fsid_of(&mnt).is_some() {
                return fail(format!("{mnt} is still mounted"));
            }
            let _ = std::fs::remove_dir(&mnt);
            let ro = |p: &str| MountSpec { noexec: false, source: p.into(), dest: p.into(), kind: MountKind::RoNullfs, size_mb: None, owner: None };
            let mut argv: Vec<String> = ["atrium-capsa-local", "--root-fd", "3", "--fuse-fd", "4", "--control-fd", "5"].iter().map(|a| a.to_string()).collect();
            if read_only {
                argv.push("--ro".into());
            }
            let req = CreateJailRequest {
                class: None,
                devices: vec![],
                name: name.clone(),
                path: root,
                children_max: 0,
                mounts: STICK_MOUNTS.iter().map(|m| ro(m)).collect(),
                devfs_ruleset: 22,
                network: NetworkConfig::Disable,
                exec: Some(ExecSpec { cwd: None, groups: vec![], path: STICK_EXEC.into(), argv, env: vec![], uid, gid, stdio: false, listen: Vec::new(), ready: false }),
                rctl: None,
                hostname: None,
                hostid: None,
                hostuuid: None,
                allow_mlock: false,
                allow_tessera_keys: false,
                allow_tessera_backup: false,
                allow_vmm: false,
                syscall_profile: Some("fuse-server".into()),
                devfs_grant: None,
                devfs_grants: vec![],
                fuse: Some(FuseServe { device: String::new(), mountpoint: mnt.clone(), read_only, control: true, root_dir: t.mnt.clone(), disk: false }),
            };
            let (ours, theirs) = match UnixStream::pair() {
                Ok(p) => p,
                Err(e) => return fail(format!("socketpair: {e}")),
            };
            let sent = Client::connect(&self.jaild).and_then(|mut c| c.send_with_fds(&Request::CreateJail(req), &[theirs.as_fd()], 1));
            drop(theirs);
            match sent {
                Ok((Response::JailCreated(r), fds)) => {
                    eprintln!("atrium-dispensatord: {device}: {name} serves it for grants (jid {}, pid {}{})", r.jid, r.pid, if read_only { ", ro" } else { "" });
                    self.controls.insert(device.to_string(), ours);
                    if let Some(&raw) = fds.first() {
                        // SAFETY: jaild just passed us this procdesc; held, it keeps the jail.
                        self.stick_servers.insert(device.to_string(), unsafe { OwnedFd::from_raw_fd(raw) });
                    }
                    // A server that fails at once (it never got into its
                    // jail, say) is gone again before anything waits on it.
                    let exited = self.stick_servers.get(device).is_some_and(|pd| {
                        let mut p = libc::pollfd { fd: pd.as_raw_fd(), events: libc::POLLHUP, revents: 0 };
                        // SAFETY: one valid pollfd.
                        (unsafe { libc::poll(&mut p, 1, 500) }) > 0
                    });
                    if exited {
                        fail("it exited at once (see its log under /var/log/atrium)".into());
                        self.stop_stick_server(device);
                    }
                }
                other => {
                    unmount_force(Path::new(&mnt));
                    fail(format!("jaild: {other:?}"));
                }
            }
        }

        /// End a trusted stick's grants and its server, so nothing but the
        /// person's own programs holds the stick.
        fn stop_stick_server(&mut self, device: &str) {
            let had = self.stick_servers.remove(device);
            if had.is_none() && !self.controls.contains_key(device) {
                return;
            }
            self.end_grants(|g| g.part == device);
            self.controls.remove(device);
            let name = stick_jail(device);
            let _ = Client::connect(&self.jaild).and_then(|mut c| c.send(&Request::RemoveJail { jid: None, name: Some(name.clone()) }));
            // Its folder descriptor goes with the process: wait for that.
            if let Some(pd) = &had {
                let mut p = libc::pollfd { fd: pd.as_raw_fd(), events: libc::POLLHUP, revents: 0 };
                // SAFETY: one valid pollfd.
                unsafe { libc::poll(&mut p, 1, 2000) };
            }
            drop(had);
            let root = format!("{}/{name}", dispensator::share::JAIL_ROOT);
            for d in STICK_MOUNTS.iter().rev().chain(["/dev"].iter()) {
                unmount_force(Path::new(&format!("{root}{d}")));
            }
            let mnt = stick_mountpoint(device);
            unmount_force(Path::new(&mnt));
            // Never a path lookup into a FUSE mount still there.
            if jaild::ffi::fsid_of(&mnt).is_none() {
                let _ = std::fs::remove_dir(&mnt);
            }
            eprintln!("atrium-dispensatord: {device}: {name} removed");
        }

        /// Unmount a trusted stick (gently, then by force: it was unplugged
        /// or the session went), record its generation in the key's item,
        /// and drop the key from the kernel.
        fn stop_sealed(&mut self, device: &str) {
            self.locked.remove(device);
            self.older.remove(device);
            self.stop_stick_server(device);
            let Some(t) = self.trusted.remove(device) else { return };
            if jaild::ffi::unmount_at(&t.mnt, 0).is_err() {
                let _ = jaild::ffi::unmount_at(&t.mnt, libc::MNT_FORCE);
            }
            match vk_call(&["record", &t.user, &t.persona, &dispensator::sealed::hex(&t.key_id)]) {
                Ok(hw) => eprintln!("atrium-dispensatord: {device}: generation {hw} recorded"),
                Err(st) => eprintln!("atrium-dispensatord: {device}: recording the generation failed (arcad {st})"),
            }
            if let Some(r) = &self.keyring {
                tkey_drop(r, t.key_id);
            }
        }

        /// Erase a stick and make it a sealed one for a persona of the
        /// session's person (§7.1): arcad mints the key and loads it, the
        /// kernel formats with it, and the stick is mounted as theirs.
        fn format(&mut self, f: &atrium_media::Format) -> (u8, String) {
            use dispensator::sealed::{arca, hex, unhex16};
            let Session::Active { user, uid, gid } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session to make the stick for".into());
            };
            let Some(ring) = self.keyring.as_ref().and_then(|r| r.try_clone().ok()) else {
                return (mstatus::FAILED, "no Tessera keyring on this machine".into());
            };
            let Some(driver) = self.media.driver_of(&f.part).map(String::from) else {
                return (mstatus::NOT_FOUND, format!("{} is not a stick here", f.part));
            };
            // A backup disk always has a recovery slot (BK-M1).
            if f.backup && !f.recovery {
                return (mstatus::MALFORMED, "a backup disk needs a recovery code".into());
            }
            let Some(mnt) = self.mount_of(&f.part) else { return (mstatus::NOT_FOUND, format!("{} has no mount point", f.part)) };
            // Everything on it now goes: its server or mount first, and
            // nothing may hold it open.
            let inst: Vars = [("part".to_string(), f.part.clone())].into_iter().collect();
            if jaild::ffi::unmount_at(&mnt, 0).is_err_and(|e| e.raw_os_error() == Some(libc::EBUSY)) {
                return (mstatus::BUSY, format!("{mnt} is busy: close the files open on it first"));
            }
            self.stop(&driver, &f.part, &inst);
            let mut uuid = [0u8; 16];
            if std::fs::File::open("/dev/urandom").and_then(|mut r| std::io::Read::read_exact(&mut r, &mut uuid)).is_err() {
                return (mstatus::FAILED, "no randomness".into());
            }
            let key_id = match vk_call(&["mint", &user, &f.persona, &hex(&uuid), &f.label]) {
                Ok(k) => match unhex16(&k) {
                    Some(k) => k,
                    None => return (mstatus::FAILED, "arcad gave no key id".into()),
                },
                Err(st) if st == arca::LOCKED => return (mstatus::FAILED, format!("{user}'s Arca is locked")),
                Err(st) => return (mstatus::FAILED, format!("arcad refused the key (status {st})")),
            };
            // A recovery code (§7.4): arcad wraps the key under it; the
            // code goes back to the person in this reply, once.
            let mut code = None;
            let mut slot = None;
            if f.recovery {
                let r = vk_call(&["recovery", &user, &f.persona, &hex(&key_id), &hex(&uuid)]);
                let parsed = r.as_ref().ok().and_then(|a| {
                    let (h, c) = a.split_once(' ')?;
                    let b: [u8; 256] = dispensator::sealed::unhex(h)?.try_into().ok()?;
                    Some((b, c.to_string()))
                });
                let Some((b, c)) = parsed else {
                    tkey_drop(&ring, key_id);
                    return (mstatus::FAILED, format!("arcad made no recovery code ({})", r.err().unwrap_or(255)));
                };
                slot = Some(b);
                code = Some(c);
            }
            let backup_mnt = dispensator::sealed::backup_mountpoint(&uuid);
            if f.backup {
                if let Err(e) = backup_root().and_then(|()| backup_dir(&backup_mnt)) {
                    tkey_drop(&ring, key_id);
                    return (mstatus::FAILED, format!("{}: {e}", dispensator::sealed::BACKUP_ROOT));
                }
            }
            if let Err(e) = tkey_format(&ring, &f.part, key_id, uuid, slot.as_ref(), f.backup) {
                tkey_drop(&ring, key_id);
                return (mstatus::FAILED, format!("format {}: {e}", f.part));
            }
            let mnt = if f.backup { backup_mnt } else { mnt };
            let _ = std::fs::create_dir_all(&mnt);
            if let Err(e) = mount_tessera(&f.part, &mnt) {
                tkey_drop(&ring, key_id);
                return (mstatus::FAILED, format!("formatted, but the mount failed: {e}"));
            }
            // The new stick is its person's: a private top folder. A
            // backup disk's top stays root's: only the kernel writes it.
            if !f.backup {
                let _ = std::os::unix::fs::chown(&mnt, Some(uid), Some(gid));
            }
            let _ = std::fs::set_permissions(&mnt, std::os::unix::fs::PermissionsExt::from_mode(0o700));
            if code.is_some() {
                self.recoverable.insert(f.part.clone());
            } else {
                self.recoverable.remove(&f.part);
            }
            self.trusted.insert(f.part.clone(), Trusted { mnt: mnt.clone(), user: user.clone(), persona: f.persona.clone(), key_id, read_only: false, label: f.label.clone(), backup: f.backup, uuid });
            self.serve_trusted(&f.part);
            self.publish();
            eprintln!("atrium-dispensatord: {}: sealed {} for {user}/{}{}, mounted at {mnt}", f.part, if f.backup { "backup disk" } else { "stick" }, f.persona, if code.is_some() { " with a recovery code" } else { "" });
            let what = if f.backup { "backup disk" } else { "sealed stick" };
            match code {
                Some(c) => (mstatus::OK, format!("{} is now {}'s {what}; recovery code {c}", f.part, f.persona)),
                None => (mstatus::OK, format!("{} is now {}'s {what}", f.part, f.persona)),
            }
        }

        /// "This stick is older than the last time it was used here. Open
        /// read-only?" (§8): arcad asks Sigillum to verify the person, then
        /// reloads the key for read-only use below its high-water mark, and
        /// the kernel mounts the copy read-only. `make_current` can then
        /// make it the current copy.
        fn open_older(&mut self, part: &str) -> (u8, String) {
            use dispensator::sealed::{arca, hex};
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some(o) = self.older.get(part).cloned() else {
                return (mstatus::NOT_FOUND, format!("{part} is not an older copy of a stick of yours"));
            };
            let Some(mnt) = self.place_for(part, o.backup, &o.uuid) else { return (mstatus::NOT_FOUND, format!("{part} has no mount point")) };
            match vk_call(&["older", &user, &o.persona, &hex(&o.key_id), &hex(&o.uuid)]) {
                Ok(_) => {}
                Err(st) if st == arca::NEEDS_VERIFICATION => return (mstatus::NOT_ALLOWED, "not verified".into()),
                Err(st) if st == arca::LOCKED => return (mstatus::FAILED, format!("{user}'s Arca is locked")),
                Err(st) => return (mstatus::FAILED, format!("arcad refused (status {st})")),
            }
            let _ = std::fs::create_dir_all(&mnt);
            if let Err(e) = mount_tessera_flags(part, &mnt, libc::MNT_RDONLY) {
                if let Some(r) = &self.keyring {
                    tkey_drop(r, o.key_id);
                }
                return (mstatus::FAILED, format!("the kernel refused it: {e}"));
            }
            self.locked.remove(part);
            self.older.remove(part);
            self.trusted.insert(part.to_string(), Trusted { mnt: mnt.clone(), user: user.clone(), persona: o.persona.clone(), key_id: o.key_id, read_only: true, label: o.label.clone(), backup: o.backup, uuid: o.uuid });
            self.serve_trusted(part);
            self.publish();
            eprintln!("atrium-dispensatord: {part}: an older copy of {user}/{}, opened read-only at {mnt}", o.persona);
            (mstatus::OK, format!("{part} opened read-only"))
        }

        /// "Use this copy as current" (§8) for an older copy opened
        /// read-only: its read-only mount and server go, arcad (once Sigillum
        /// verifies the person) lowers the key's high-water mark to the
        /// generation the kernel saw mounted and reloads the key as usual,
        /// and the kernel mounts it writable. Refused or unverified, it goes
        /// back as it was.
        fn make_current(&mut self, part: &str) -> (u8, String) {
            use dispensator::sealed::{arca, hex, Header};
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some((mnt, persona, key_id)) = self.trusted.get(part).filter(|t| t.read_only && t.user == user).map(|t| (t.mnt.clone(), t.persona.clone(), t.key_id)) else {
                return (mstatus::NOT_FOUND, format!("{part} is not an older copy opened read-only"));
            };
            let Header::Sealed { key_id: on_disk, uuid, .. } = dispensator::sealed::header(&read_sectors(part)) else {
                return (mstatus::FAILED, format!("{part}: no sealed header"));
            };
            if on_disk != key_id {
                return (mstatus::FAILED, format!("{part} changed under us"));
            }
            self.stop_stick_server(part);
            if let Err(e) = jaild::ffi::unmount_at(&mnt, 0) {
                self.serve_trusted(part);
                self.sync_standing();
                return if e.raw_os_error() == Some(libc::EBUSY) {
                    (mstatus::BUSY, format!("{mnt} is busy: close the files open on it first"))
                } else {
                    (mstatus::FAILED, format!("unmount {mnt}: {e}"))
                };
            }
            let back = |me: &mut Self| {
                if mount_tessera_flags(part, &mnt, libc::MNT_RDONLY).is_ok() {
                    me.serve_trusted(part);
                    me.sync_standing();
                } else {
                    me.trusted.remove(part);
                    me.locked.insert(part.to_string());
                }
                me.publish();
            };
            let gen = match vk_call(&["current", &user, &persona, &hex(&key_id), &hex(&uuid)]) {
                Ok(g) => g,
                Err(st) => {
                    back(self);
                    return match st {
                        s if s == arca::NEEDS_VERIFICATION => (mstatus::NOT_ALLOWED, "not verified".into()),
                        s if s == arca::LOCKED => (mstatus::FAILED, format!("{user}'s Arca is locked")),
                        s => (mstatus::FAILED, format!("arcad refused (status {s})")),
                    };
                }
            };
            if let Err(e) = mount_tessera(part, &mnt) {
                // The key now opens it writable, or nothing does: Locked.
                self.trusted.remove(part);
                self.locked.insert(part.to_string());
                self.publish();
                return (mstatus::FAILED, format!("the kernel refused it writable: {e}"));
            }
            if let Some(t) = self.trusted.get_mut(part) {
                t.read_only = false;
            }
            self.serve_trusted(part);
            self.sync_standing();
            self.publish();
            eprintln!("atrium-dispensatord: {part}: now {user}/{persona}'s current copy (high-water {gen}), mounted writable at {mnt}");
            (mstatus::OK, format!("{part} is now the current copy"))
        }

        /// "Forget this stick's key" (§9): its server and mount go, arcad
        /// (once Sigillum verifies the person) deletes the key and the
        /// kernel drops it, and the stick shows Locked: openable again only
        /// with its recovery code, if it has one. Refused or unverified, it
        /// is mounted again as it was.
        fn forget(&mut self, part: &str) -> (u8, String) {
            use dispensator::sealed::{arca, hex};
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some(t) = self.trusted.get(part).filter(|t| t.user == user).cloned() else {
                return (mstatus::NOT_FOUND, format!("{part} is not an open sealed stick of yours"));
            };
            self.stop_stick_server(part);
            if let Err(e) = jaild::ffi::unmount_at(&t.mnt, 0) {
                self.serve_trusted(part);
                self.sync_standing();
                return if e.raw_os_error() == Some(libc::EBUSY) {
                    (mstatus::BUSY, format!("{} is busy: close the files open on it first", t.mnt))
                } else {
                    (mstatus::FAILED, format!("unmount {}: {e}", t.mnt))
                };
            }
            // Record where it got to first: if the person backs out, the
            // key still knows the stick as it is now.
            if !t.read_only {
                let _ = vk_call(&["record", &user, &t.persona, &hex(&t.key_id)]);
            }
            if let Err(st) = vk_call(&["forget", &user, &t.persona, &hex(&t.key_id)]) {
                let flags = if t.read_only { libc::MNT_RDONLY } else { 0 };
                if mount_tessera_flags(part, &t.mnt, flags).is_ok() {
                    self.serve_trusted(part);
                    self.sync_standing();
                } else {
                    self.trusted.remove(part);
                    self.locked.insert(part.to_string());
                }
                self.publish();
                return match st {
                    s if s == arca::NEEDS_VERIFICATION => (mstatus::NOT_ALLOWED, "not verified".into()),
                    s if s == arca::LOCKED => (mstatus::FAILED, format!("{user}'s Arca is locked")),
                    // Opened with its code for this session only: nothing kept.
                    s if s == arca::DENIED => (mstatus::NOT_FOUND, format!("{part}'s key isn't kept on this machine: eject it")),
                    s => (mstatus::FAILED, format!("arcad refused (status {s})")),
                };
            }
            // arcad dropped it from the kernel too; this is belt and braces.
            if let Some(r) = &self.keyring {
                tkey_drop(r, t.key_id);
            }
            self.trusted.remove(part);
            self.locked.insert(part.to_string());
            self.publish();
            let code = self.recoverable.contains(part);
            eprintln!("atrium-dispensatord: {part}: {user}/{}'s key forgotten; Locked{}", t.persona, if code { " (it has a recovery code)" } else { "" });
            (mstatus::OK, if code { format!("{part}'s key is forgotten; its recovery code still opens it") } else { format!("{part}'s key is forgotten") })
        }

        /// Remove a stick's recovery code (§7.4): the kernel zeroes its
        /// slot in the mounted volume's superblock, and the fsync that
        /// follows writes both copies. Only the person's own writable
        /// mount; nothing to verify, since it only takes a way in away.
        /// "Back up <persona> to this disk", or stop (backup.md §13.2).
        /// arcad has Sigillum verify the person with words naming the
        /// persona and the disk, then keeps (or deletes) the disk's copy
        /// of the persona's folder key; to start, the kernel then adopts
        /// the persona's group on the disk, so copies into it are allowed.
        /// Asked again, both steps answer as already done.
        fn backup(&mut self, b: &atrium_media::Backup, stop: bool) -> (u8, String) {
            use dispensator::sealed::{arca, hex, Header};
            use std::os::unix::fs::OpenOptionsExt;
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some(t) = self.trusted.get(&b.part).filter(|t| t.backup && t.user == user && (stop || !t.read_only)).cloned() else {
                return (mstatus::NOT_FOUND, format!("{} is not an open backup disk of yours", b.part));
            };
            let Header::Sealed { uuid, backup: true, .. } = dispensator::sealed::header(&read_sectors(&b.part)) else {
                return (mstatus::FAILED, format!("{}: no backup disk header", b.part));
            };
            let name = if t.label.is_empty() { b.part.clone() } else { t.label.clone() };
            let op = if stop { "gk-drop" } else { "gk-adopt" };
            let answer = match vk_call(&[op, &user, &b.persona, &hex(&uuid)]) {
                Ok(a) => a,
                Err(st) if st == arca::NEEDS_VERIFICATION => return (mstatus::NOT_ALLOWED, "not verified".into()),
                Err(st) if st == arca::LOCKED => return (mstatus::FAILED, format!("{user}'s Arca or {} is locked", b.persona)),
                Err(st) if st == arca::DENIED && stop => return (mstatus::NOT_FOUND, format!("{} isn't backed up to {name}", b.persona)),
                Err(st) if st == arca::DENIED => return (mstatus::NOT_ALLOWED, format!("{user}'s Arca holds no key for {name}")),
                Err(st) if st == arca::UNSUPPORTED => return (mstatus::FAILED, format!("{} has no encrypted folders to back up", b.persona)),
                Err(st) => return (mstatus::FAILED, format!("arcad refused (status {st})")),
            };
            if stop {
                eprintln!("atrium-dispensatord: {}: {user}/{} no longer backed up here", b.part, b.persona);
                return (mstatus::OK, format!("{} is no longer backed up to {name}; its versions stay on the disk", b.persona));
            }
            let Some(dispensator::sealed::GkAdopted { key_id, group, key_uuid, restore }) = dispensator::sealed::gk_adopt_answer(&answer) else {
                return (mstatus::FAILED, "arcad's answer was not a key".into());
            };
            let dir = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&t.mnt) {
                Ok(d) => d,
                Err(e) => return (mstatus::FAILED, format!("{}: {e}", t.mnt)),
            };
            if jaild::ffi::fsid_of(&t.mnt).is_none() {
                return (mstatus::FAILED, format!("{} is not mounted", t.mnt));
            }
            let mut a = GroupAdopt { key_id, group_id: group, suite: 0, pad: 0, key_uuid };
            // SAFETY: `a` is a live tessera_ioc_group_adopt (size asserted)
            // for the call; the descriptor is ours.
            if unsafe { libc::ioctl(dir.as_raw_fd(), TESSERA_IOC_GROUP_ADOPT, &mut a as *mut GroupAdopt) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EEXIST) {
                    return (mstatus::FAILED, format!("the kernel didn't adopt {}'s folders on {name}: {e}", b.persona));
                }
            }
            if let Err(e) = dir.sync_all() {
                return (mstatus::FAILED, format!("adopted, but not yet written: {e}"));
            }
            // What a new computer restores from (backup.md §15 B4a, B4b):
            // the slot that opens the disk with the recovery key, then the
            // persona's envelope, then a commit so both are on the disk.
            let anywhere = match restore {
                Some(rs) => {
                    let mut slot = rs.slot;
                    // SAFETY: 256 bytes, the size the command encodes; the
                    // descriptor is ours.
                    if unsafe { libc::ioctl(dir.as_raw_fd(), TESSERA_IOC_SET_RK_SLOT, slot.as_mut_ptr()) } != 0 {
                        let e = std::io::Error::last_os_error();
                        if e.raw_os_error() == Some(libc::ENOSPC) {
                            return (mstatus::FAILED, format!("backed up, but {name} has no room for another person's recovery key, so it restores on this computer only"));
                        }
                        return (mstatus::FAILED, format!("backed up, but {name} can't yet open with the recovery key: {e}"));
                    }
                    if let Err(e) = dispensator::sealed::keep_envelope(&dir, group, &rs.envelope).and_then(|()| dir.sync_all()) {
                        return (mstatus::FAILED, format!("backed up, but the key for a new computer wasn't written to {name}: {e}"));
                    }
                    true
                }
                None => false,
            };
            eprintln!("atrium-dispensatord: {}: {user}/{} backed up here (group {group}, envelope {anywhere})", b.part, b.persona);
            let whereto = if anywhere { "it can be restored on a new computer with your recovery key" } else { "it can be restored on this computer only" };
            (mstatus::OK, format!("{} is backed up to {name} from now on; {whereto}", b.persona))
        }

        /// A group's folder names on the session person's backup disk: kept
        /// (not on an older copy opened read-only), or read back.
        /// The session person's Arca store copy for the disk (arcad's
        /// GK_STORE, part by part), kept as `.horreum/arca/<user>.store`
        /// (backup.md §15.13). Too large: refused, nothing kept.
        fn backup_store(&mut self, b: &atrium_media::BackupStore) -> (u8, String) {
            use dispensator::sealed::{hex, unhex};
            use std::os::unix::fs::OpenOptionsExt;
            const STORE_MAX: usize = 16 << 20;
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some(t) = self.trusted.values().find(|t| t.backup && t.user == user && hex(&t.uuid) == b.disk).cloned() else {
                return (mstatus::NOT_FOUND, "not an open backup disk of the session's".into());
            };
            if t.read_only {
                return (mstatus::FAILED, "an older copy is read-only".into());
            }
            let mut blob: Vec<u8> = Vec::new();
            loop {
                let a = match vk_call(&["gk-store", &user, &b.disk, &blob.len().to_string()]) {
                    Ok(a) => a,
                    Err(st) => return (mstatus::FAILED, format!("passwords not copied: arcad refused (status {st})")),
                };
                let Some((total, part)) = a.split_once(' ').and_then(|(n, h)| Some((n.parse::<usize>().ok()?, unhex(h)?))) else {
                    return (mstatus::FAILED, "passwords not copied: arcad's answer was not understood".into());
                };
                if total > STORE_MAX || part.is_empty() || blob.len() + part.len() > total {
                    return (mstatus::FAILED, "passwords not copied: too large".into());
                }
                blob.extend_from_slice(&part);
                if blob.len() == total {
                    break;
                }
            }
            let dir = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&t.mnt) {
                Ok(d) => d,
                Err(e) => return (mstatus::FAILED, format!("{}: {e}", t.mnt)),
            };
            if jaild::ffi::fsid_of(&t.mnt).is_none() {
                return (mstatus::FAILED, format!("{} is not mounted", t.mnt));
            }
            match dispensator::sealed::keep_store(&dir, &user, &blob) {
                Ok(()) => (mstatus::OK, blob.len().to_string()),
                Err(e) => (mstatus::FAILED, format!("passwords not copied: {e}")),
            }
        }

        fn backup_names(&mut self, n: &atrium_media::BackupNames) -> (u8, String) {
            use dispensator::sealed::hex;
            use std::os::unix::fs::OpenOptionsExt;
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some(t) = self.trusted.values().find(|t| t.backup && t.user == user && hex(&t.uuid) == n.disk).cloned() else {
                return (mstatus::NOT_FOUND, "not an open backup disk of the session's".into());
            };
            if n.names.is_some() && t.read_only {
                return (mstatus::FAILED, "an older copy is read-only".into());
            }
            let dir = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&t.mnt) {
                Ok(d) => d,
                Err(e) => return (mstatus::FAILED, format!("{}: {e}", t.mnt)),
            };
            if jaild::ffi::fsid_of(&t.mnt).is_none() {
                return (mstatus::FAILED, format!("{} is not mounted", t.mnt));
            }
            // arcad MACs the names under the person's backup key
            // (backup.md §15.12): a disk's holder can't swap which old
            // folder a name brings back.
            let mac = |text: &str| vk_call_in(&["gk-names", &user, &n.disk, &n.group.to_string()], Some(&hex(text.as_bytes())));
            match &n.names {
                Some(names) => {
                    let text = atrium_media::names_text(names);
                    let m = match mac(&text) {
                        Ok(m) => m,
                        Err(st) => return (mstatus::FAILED, format!("folder names not kept: arcad refused (status {st})")),
                    };
                    match dispensator::sealed::keep_names(&dir, n.group, &dispensator::sealed::names_file(&m, &text)) {
                        Ok(()) => (mstatus::OK, String::new()),
                        Err(e) => (mstatus::FAILED, format!("folder names not kept: {e}")),
                    }
                }
                None => match dispensator::sealed::read_names(&dir, n.group) {
                    Ok(file) if file.is_empty() => (mstatus::OK, String::new()),
                    Ok(file) => {
                        let Some((want, text)) = dispensator::sealed::names_split(&file) else {
                            eprintln!("atrium-dispensatord: {}: the folder names of group {} have no MAC: none read", t.mnt, n.group);
                            return (mstatus::OK, String::new());
                        };
                        match mac(text) {
                            Ok(m) if dispensator::sealed::same_mac(&m, want) => (mstatus::OK, atrium_media::names_text(&atrium_media::names_parse(text))),
                            Ok(_) => {
                                eprintln!("atrium-dispensatord: {}: the folder names of group {} fail their MAC: none read", t.mnt, n.group);
                                (mstatus::OK, String::new())
                            }
                            Err(st) => (mstatus::FAILED, format!("folder names not read: arcad refused (status {st})")),
                        }
                    }
                    Err(e) => (mstatus::FAILED, format!("folder names not read: {e}")),
                },
            }
        }

        fn remove_code(&mut self, part: &str) -> (u8, String) {
            use std::os::unix::fs::OpenOptionsExt;
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            let Some(t) = self.trusted.get(part).filter(|t| t.user == user && !t.read_only).cloned() else {
                return (mstatus::NOT_FOUND, format!("{part} is not an open sealed stick of yours"));
            };
            if !self.recoverable.contains(part) {
                return (mstatus::NOT_FOUND, format!("{part} has no recovery code"));
            }
            let dir = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&t.mnt) {
                Ok(d) => d,
                Err(e) => return (mstatus::FAILED, format!("{}: {e}", t.mnt)),
            };
            // Never a path into someone else's mount: it must be the stick's.
            if jaild::ffi::fsid_of(&t.mnt).is_none() {
                return (mstatus::FAILED, format!("{} is not mounted", t.mnt));
            }
            // SAFETY: an _IO command on a descriptor we own; no argument.
            if unsafe { libc::ioctl(dir.as_raw_fd(), TESSERA_IOC_CLEAR_RECOVERY) } != 0 {
                let e = std::io::Error::last_os_error();
                return (mstatus::FAILED, format!("the kernel didn't remove it: {e}"));
            }
            if let Err(e) = dir.sync_all() {
                return (mstatus::FAILED, format!("removed, but not yet written: {e}"));
            }
            self.recoverable.remove(part);
            self.publish();
            eprintln!("atrium-dispensatord: {part}: {user}/{}'s recovery code removed", t.persona);
            (mstatus::OK, format!("{part}'s recovery code is removed"))
        }

        /// A Locked stick opened with its recovery code (§7.4): arcad
        /// unwraps its key from the slot (and keeps it, if asked), then the
        /// kernel mounts it as for a stick found in Arca.
        fn adopt(&mut self, a: &atrium_media::Adopt) -> (u8, String) {
            use dispensator::sealed::{arca, hex, Header};
            let Session::Active { user, .. } = self.session.clone() else {
                return (mstatus::NOT_ALLOWED, "no unlocked session".into());
            };
            if !self.locked.contains(&a.part) {
                return (mstatus::NOT_FOUND, format!("{} is not Locked", a.part));
            }
            let b = read_sectors(&a.part);
            let (Header::Sealed { key_id, uuid, backup, .. }, Some(slot)) = (dispensator::sealed::header(&b), dispensator::sealed::recovery_slot(&b)) else {
                return (mstatus::NOT_FOUND, format!("{} has no recovery code", a.part));
            };
            let Some(mnt) = self.place_for(&a.part, backup, &uuid) else { return (mstatus::NOT_FOUND, format!("{} has no mount point", a.part)) };
            let keep = if a.keep { "keep" } else { "once" };
            let code = if a.handle == [0; 16] { a.code.clone() } else { format!("held:{}", hex(&a.handle)) };
            // arcad answers the name the stick was given, sealed in its slot.
            let label = match vk_call_in(&["adopt", &user, &a.persona, &hex(&key_id), &hex(&uuid), &hex(&slot), keep], Some(&code)) {
                Ok(n) => dispensator::sealed::label_from_hex(&n),
                Err(st) if st == arca::DENIED => return (mstatus::NOT_ALLOWED, "that isn't this stick's recovery code".into()),
                Err(st) if st == arca::MALFORMED => return (mstatus::MALFORMED, "that isn't a recovery code: check it for typos".into()),
                Err(st) if st == arca::LOCKED => return (mstatus::FAILED, format!("{user}'s Arca is locked")),
                Err(st) => return (mstatus::FAILED, format!("arcad couldn't open it (status {st})")),
            };
            let _ = std::fs::create_dir_all(&mnt);
            if let Err(e) = mount_tessera(&a.part, &mnt) {
                if let Some(r) = &self.keyring {
                    tkey_drop(r, key_id);
                }
                return (mstatus::FAILED, format!("the code opened its key, but the kernel refused the stick: {e}"));
            }
            self.locked.remove(&a.part);
            // Its name, for the file manager's word that it's open.
            let named = if label.is_empty() { String::new() } else { format!("; named {label}") };
            self.trusted.insert(a.part.clone(), Trusted { mnt: mnt.clone(), user: user.clone(), persona: a.persona.clone(), key_id, read_only: false, label, backup, uuid });
            self.serve_trusted(&a.part);
            self.publish();
            eprintln!("atrium-dispensatord: {}: opened with its recovery code for {user}/{} ({keep}), mounted at {mnt}", a.part, a.persona);
            (mstatus::OK, format!("{} opened for {}{named}", a.part, a.persona))
        }

        fn stop(&mut self, driver: &str, device: &str, vars: &Vars) {
            self.stop_sealed(device);
            let Some(d) = self.planner.rules().drivers.get(driver) else { return };
            let Some((name, path)) = stop_names(d, vars) else { return };
            let mounts: Vec<_> = d.mounts_ro.iter().chain(&d.listen_dir).cloned().collect();
            let had = self.drivers.remove(&(driver.to_string(), device.to_string())).is_some();
            self.end_grants(|g| g.part == device);
            self.controls.remove(device);
            let rm = Request::RemoveJail { jid: None, name: Some(name.clone()) };
            let _ = Client::connect(&self.jaild).and_then(|mut c| c.send(&rm));
            Self::unmount_all(&path, &mounts);
            if had {
                eprintln!("atrium-dispensatord: {name} removed");
            }
        }
    }
}

/// Open a disk for its FUSE server. A disk GEOM has just made is still
/// being tasted (its partition and label classes hold it open), and a
/// writer's open, which GEOM makes exclusive, gets EPERM until they let
/// go: try again for up to 3 s. Opening it to probe would not do, since a
/// writer's close makes GEOM taste it again.
fn open_disk(path: &str, write: bool) -> std::io::Result<std::fs::File> {
    let mut tries = 0;
    loop {
        match std::fs::OpenOptions::new().read(true).write(write).open(path) {
            Err(e) if write && matches!(e.raw_os_error(), Some(libc::EPERM | libc::EBUSY)) && tries < 30 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            r => {
                if tries > 0 {
                    eprintln!("atrium-dispensatord: {path}: busy for about {tries}00 ms before it opened ({})", if r.is_ok() { "ok" } else { "gave up" });
                }
                return r;
            }
        }
    }
}
