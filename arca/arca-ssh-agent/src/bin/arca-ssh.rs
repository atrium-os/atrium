#![deny(clippy::undocumented_unsafe_blocks)]

//! arca-ssh: the person's SSH keys in Arca (arca.md §9.1).
//!
//!     arca-ssh new [--persona P] [--verify-each-use] [--p256] COMMENT
//!                                           make a key; prints its id and public line.
//!                                           --p256: ecdsa-sha2-nistp256, which also
//!                                           signs bundles (`opifex token agent`)
//!     arca-ssh list [--persona P]           keys, public lines, the workspaces granted
//!     arca-ssh grant [--persona P] ID WORKSPACE
//!     arca-ssh revoke [--persona P] ID WORKSPACE
//!     arca-ssh delete [--persona P] ID
//!     arca-ssh token [--persona P] HOST USERNAME   an HTTPS token (git, a
//!                                           registry), read from stdin;
//!                                           grant it like a key
//!
//! The persona defaults to personal. The agent acts as whoever runs this
//! (the kernel's peer uid); the private key never leaves Arca.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut persona = "personal".to_string();
    if let Some(i) = args.iter().position(|a| a == "--persona") {
        if i + 1 >= args.len() {
            return usage();
        }
        persona = args.remove(i + 1);
        args.remove(i);
    }
    let Some(verb) = args.first().cloned() else { return usage() };
    let rest = &args[1..];
    let line = match (verb.as_str(), rest.len()) {
        ("new", _) => {
            let (mut touch, mut p256, mut i) = (false, false, 0);
            while let Some(f) = rest.get(i).filter(|f| f.starts_with("--")) {
                match f.as_str() {
                    "--verify-each-use" => touch = true,
                    "--p256" => p256 = true,
                    _ => return usage(),
                }
                i += 1;
            }
            if i >= rest.len() {
                return usage();
            }
            let verb = format!("new{}{}", if p256 { "-p256" } else { "" }, if touch { "-touch" } else { "" });
            format!("{verb} {persona} {}", rest[i..].join(" "))
        }
        ("list", 0) => format!("list {persona}"),
        ("grant" | "revoke", 2) => format!("{verb} {persona} {} {}", rest[0], rest[1]),
        ("delete", 1) => format!("delete {persona} {}", rest[0]),
        ("token", 2) => {
            let tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
            if tty {
                eprintln!("arca-ssh: paste the token for {} and press Return (not shown)", rest[0]);
            }
            let mut t = String::new();
            let read = no_echo(tty, || std::io::stdin().read_line(&mut t));
            if read.is_err() || t.trim().is_empty() {
                eprintln!("arca-ssh: no token on stdin");
                return ExitCode::FAILURE;
            }
            format!("token {persona} {} {}\n{}", rest[0], rest[1], t.trim())
        }
        _ => return usage(),
    };
    let root = std::env::var("SSH_AGENT_ROOT").unwrap_or_else(|_| arca_ssh_agent::SOCKET_ROOT.into());
    let path = format!("{root}/{}", arca_ssh_agent::CONTROL);
    let mut s = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("arca-ssh: {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if writeln!(s, "{line}").is_err() {
        return ExitCode::FAILURE;
    }
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    match out.split_once('\n').map(|(a, b)| (a, b)).unwrap_or((out.trim_end(), "")) {
        ("ok", body) => {
            print!("{body}");
            ExitCode::SUCCESS
        }
        (err, _) => {
            eprintln!("arca-ssh: {}", err.strip_prefix("error ").unwrap_or(err));
            ExitCode::FAILURE
        }
    }
}

/// Run `f` with the terminal's echo off (the token isn't shown).
fn no_echo<T>(tty: bool, f: impl FnOnce() -> T) -> T {
    // SAFETY: libc::termios is a C POD struct where all-zero is a valid bit pattern.
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: fd 0 is stdin and `old` is a valid mutable termios struct.
    let off = tty && unsafe { libc::tcgetattr(0, &mut old) } == 0 && {
        let mut t = old;
        t.c_lflag &= !libc::ECHO;
        // SAFETY: `t` is a valid initialized termios struct for fd 0.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) == 0 }
    };
    let r = f();
    if off {
        // SAFETY: `old` was populated by tcgetattr above and restores fd 0.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &old) };
        eprintln!();
    }
    r
}

fn usage() -> ExitCode {
    eprintln!("usage: arca-ssh [--persona P] new [--verify-each-use] [--p256] COMMENT | list | grant ID WORKSPACE | revoke ID WORKSPACE | delete ID | token HOST USERNAME");
    ExitCode::from(2)
}
