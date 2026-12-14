//! navigator-fetchd — the fetcher as a process.
//!
//!   navigator-fetchd [--trust <pem>]        serve: one URL per stdin line,
//!                                           one framed response per URL
//!   navigator-fetchd --gate [--trust <pem>] M1's gate, printed as a table
//!                                           (also: a `--gate` line on stdin)
//!   --grant-private-network                 admit loopback, RFC 1918, link-local,
//!                                           CGNAT and ULA (threat model §2.1);
//!                                           also NAVIGATOR_FETCH_GRANT_PRIVATE_NETWORK=1.
//!                                           Off by default. Never admits metadata.
//!
//! ★ ONE PROCESS IS ONE CONVERSION. Every URL served by this process shares
//! one `Conversation`, so the first answer for a host is pinned for the
//! process's life — the rebinding defence. A caller that reused one fetchd
//! across conversions would widen the pin past what §2.1 asks; the converter
//! starts one per conversion (`{instance}` = its pid).
//!
//! Output frame per URL: `ok <status> <redirects> <body-len> <final-url>\n`
//! then exactly body-len bytes; or `err <reason>\n`.
//!
//! `H <url>` is a hint, answered with nothing: the URL is fetched on a pool
//! (`--workers N`, default 6; `0` ignores hints) and kept until asked for.
//! Connections are kept and reused per origin (`--no-reuse`: one per
//! request, as before). See `navigator_fetch::serve` and `prefetch`.
//!
//! ★ It enters capability mode BEFORE reading its first request, so no URL a
//! caller sends is ever handled by a process that can open a file.
//!
//! ★ Started on a Unix socket instead of a pipe, it is the fetcher for the
//! person's own server (background-apps.md §4.4, `navigator_fetch::local`):
//! capability mode with no casper at all, so it can dial nothing; each
//! request brings the one connected socket it may use.

#![deny(clippy::undocumented_unsafe_blocks)]

use navigator_fetch::{addr::Policy, tls_config, Conversation};

/// Our stdin, when it is a Unix socket: navigatord's channel for the
/// local-server fetcher. A pipe (the web fetcher's) has no peer.
fn local_channel() -> Option<std::os::unix::net::UnixStream> {
    use std::os::fd::AsFd;
    let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    let s = std::os::unix::net::UnixStream::from(fd);
    s.peer_addr().is_ok().then_some(s)
}
#[cfg(target_os = "freebsd")]
use navigator_fetch::fetch;

/// ★ Off FreeBSD there is no Capsicum, so there is no sandboxed fetcher:
/// it refuses, unless asked by name for what it then is — the same serve
/// loop, protocol, address rule and pins, with NO sandbox — for measuring
/// the real fetch path on a developer's machine (legacy-web §5.4.5.7).
#[cfg(not(target_os = "freebsd"))]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|a| a == "--unconfined-for-testing") {
        eprintln!("navigator-fetchd runs sandboxed only on FreeBSD (Capsicum); the library's fetch() is portable \
                   (--unconfined-for-testing serves without a sandbox)");
        std::process::exit(2);
    }
    let trust = args.iter().position(|a| a == "--trust").and_then(|i| args.get(i + 1).cloned())
        .unwrap_or_else(|| "/etc/ssl/cert.pem".into());
    let mut policy = Policy::from_env();
    if args.iter().any(|a| a == "--grant-private-network") { policy.grant_private_network = true }
    let tls = match std::fs::read(&trust).map_err(|e| e.to_string()).and_then(|p| tls_config(&p)) {
        Ok(t) => t,
        Err(e) => { eprintln!("navigator-fetchd: {trust}: {e}"); std::process::exit(1) }
    };
    eprintln!("navigator-fetchd: ★ UNCONFINED, for testing: no sandbox");
    if let Some(chan) = local_channel() {
        if let Err(e) = navigator_fetch::local::serve(&chan) { eprintln!("navigator-fetchd: local: {e}"); std::process::exit(1) }
        return;
    }
    let (workers, reuse) = navigator_fetch::serve_options(&args);
    let conv = Conversation::new(&navigator_fetch::Direct, tls, policy).with_reuse(reuse);
    navigator_fetch::serve_with(&conv, workers, navigator_fetch::peek_window_option(&args),
                                std::io::stdin().lock(), std::io::stdout().lock(), &mut |_| {});
}

#[cfg(target_os = "freebsd")]
fn main() {
    use navigator_fetch::sandbox;
    let args: Vec<String> = std::env::args().collect();
    if let Some(chan) = local_channel() {
        if let Err(e) = sandbox::enter_bare() { eprintln!("navigator-fetchd: sandbox: {e}"); std::process::exit(1) }
        if !sandbox::in_capability_mode() {
            eprintln!("navigator-fetchd: kernel reports NOT in capability mode — refusing to serve");
            std::process::exit(1);
        }
        eprintln!("navigator-fetchd: serving your own server's sockets; no network of its own");
        if let Err(e) = navigator_fetch::local::serve(&chan) { eprintln!("navigator-fetchd: local: {e}"); std::process::exit(1) }
        return;
    }
    let trust = args.iter().position(|a| a == "--trust").and_then(|i| args.get(i + 1).cloned())
        .unwrap_or_else(|| "/etc/ssl/cert.pem".into());
    let gate = args.iter().any(|a| a == "--gate");
    let mut policy = Policy::from_env();
    if args.iter().any(|a| a == "--grant-private-network") { policy.grant_private_network = true }
    if policy.grant_private_network {
        eprintln!("navigator-fetchd: ★ PRIVATE NETWORK GRANTED — loopback and LAN addresses are reachable");
    }

    // Everything that needs a name happens here, before the sandbox.
    let pem = match std::fs::read(&trust) {
        Ok(p) => p,
        Err(e) => { eprintln!("navigator-fetchd: {trust}: {e}"); std::process::exit(1) }
    };
    let tls = match tls_config(&pem) {
        Ok(t) => t,
        Err(e) => { eprintln!("navigator-fetchd: {e}"); std::process::exit(1) }
    };
    // Positive control for the gate: before capability mode, the same file
    // IS readable — so a refusal afterwards is caused by the mode.
    let before = std::fs::File::open(&trust).is_ok();
    // ★ The control arm: run the gate's probes WITHOUT entering capability
    // mode. They must FAIL — otherwise the gate would read ECAPMODE into
    // results that do not depend on the mode at all.
    if args.iter().any(|a| a == "--gate-control") {
        let fs_probe = |path: &str| {
            let p = std::ffi::CString::new(path).unwrap();
            // SAFETY: `p` is a NUL-terminated path; probing open refusal in capability mode.
            let rc = unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            let e = if rc < 0 {
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
            } else {
                // SAFETY: `rc` is a newly opened fd >= 0.
                unsafe { libc::close(rc) };
                0
            };
            println!("control (no sandbox): open({path}) rc={rc} errno={e} — gate row would {}",
                     if rc < 0 && e == libc::ECAPMODE { "PASS (BROKEN CHECK)" } else { "FAIL (as it must)" });
        };
        fs_probe(&trust);
        fs_probe("/etc/passwd");
        println!("control (no sandbox): cap_getmode says {}", sandbox::in_capability_mode());
        std::process::exit(0);
    }
    let net = match sandbox::enter() {
        Ok(n) => n,
        Err(e) => { eprintln!("navigator-fetchd: sandbox: {e}"); std::process::exit(1) }
    };
    if !sandbox::in_capability_mode() {
        eprintln!("navigator-fetchd: kernel reports NOT in capability mode — refusing to serve");
        std::process::exit(1);
    }

    // ★ Requests in parallel (legacy-web §5.4.5.7, step 4): `H <url>` is a
    // HINT — the converter is about to ask for it — fetched on a bounded
    // pool (`--workers N`, default 6; 0 turns hints off) with connections
    // kept and reused per origin (`--no-reuse` turns that off). A plain URL
    // line is a request, answered in order, as always. Casper's channel is
    // used by one thread at a time (`Locked`); the address rule and the pins
    // are the one Conversation's, shared by every worker.
    let (workers, reuse) = navigator_fetch::serve_options(&args);
    let locked = navigator_fetch::Locked(std::sync::Mutex::new(net));
    if gate { std::process::exit(run_gate(&locked, &tls, &trust, before)) }
    let conv = Conversation::new(&locked, tls.clone(), policy).with_reuse(reuse);
    // The gate, on request, from the serving process itself — so it can be
    // run where the fetcher actually runs (a jail launches the entry with no
    // arguments).
    navigator_fetch::serve(&conv, workers, std::io::stdin().lock(), std::io::stdout().lock(),
        &mut |_| { run_gate(&locked, &tls, &trust, before); });
}

#[cfg(target_os = "freebsd")]
fn run_gate(net: &navigator_fetch::Locked<navigator_fetch::sandbox::Net>, tls: &std::sync::Arc<rustls::ClientConfig>, trust: &str, before: bool) -> i32 {
    use std::ffi::CString;
    let mut fails = 0;
    let mut row = |what: &str, ok: bool, detail: String| {
        println!("{:<4} {what:<58} {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok { fails += 1 }
    };
    let errno_of = |rc: i32| if rc < 0 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) } else { 0 };

    row("control: trust store readable BEFORE capability mode", before, trust.into());
    row("kernel reports capability mode (cap_getmode)", navigator_fetch::sandbox::in_capability_mode(), String::new());

    // The filesystem, at the syscall: each must fail with ECAPMODE, not with
    // ENOENT or EACCES — those would mean the path was looked up.
    for (name, path) in [("open", trust), ("open", "/etc/passwd"), ("open", "/"), ("open", "/tmp/nf-probe")] {
        let p = CString::new(path).unwrap();
        // SAFETY: `p` is a NUL-terminated path; probing open refusal under Capsicum.
        let rc = unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        let e = errno_of(rc);
        if rc >= 0 {
            // SAFETY: close if unexpectedly opened in a broken test environment.
            unsafe { libc::close(rc) };
        }
        row(&format!("{name}({path}) refused with ECAPMODE"), rc < 0 && e == libc::ECAPMODE, format!("rc={rc} errno={e}"));
    }
    let p = CString::new("/tmp/nf-probe-create").unwrap();
    // SAFETY: `p` is a NUL-terminated path; probing O_CREAT refusal under Capsicum.
    let rc = unsafe { libc::open(p.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC, 0o600) };
    let e = errno_of(rc);
    if rc >= 0 {
        // SAFETY: close if unexpectedly opened.
        unsafe { libc::close(rc) };
    }
    row("open(O_CREAT) refused with ECAPMODE", rc < 0 && e == libc::ECAPMODE, format!("rc={rc} errno={e}"));
    // SAFETY: zeroed `stat` is valid for `libc::stat` to populate.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let p = CString::new("/etc").unwrap();
    // SAFETY: `p` is NUL-terminated and `st` is valid writable storage.
    let rc = unsafe { libc::stat(p.as_ptr(), &mut st) };
    let e = errno_of(rc);
    row("stat(/etc) refused with ECAPMODE", rc < 0 && e == libc::ECAPMODE, format!("rc={rc} errno={e}"));
    // SAFETY: `p` is NUL-terminated; probing openat refusal under Capsicum.
    let rc = unsafe { libc::openat(libc::AT_FDCWD, p.as_ptr(), libc::O_RDONLY) };
    let e = errno_of(rc);
    if rc >= 0 {
        // SAFETY: close if unexpectedly opened.
        unsafe { libc::close(rc) };
    }
    row("openat(AT_FDCWD, /etc) refused with ECAPMODE", rc < 0 && e == libc::ECAPMODE, format!("rc={rc} errno={e}"));

    // The network, directly: a plain connect() is refused by the mode too.
    let direct = std::net::TcpStream::connect(("1.1.1.1", 443));
    let de = direct.as_ref().err().and_then(|e| e.raw_os_error()).unwrap_or(0);
    row("direct connect() refused with ECAPMODE", direct.is_err() && de == libc::ECAPMODE, format!("errno={de}"));
    // Through casper, an address it did not resolve is refused (CONNECTDNS).
    let r = net.0.lock().unwrap().connect_unresolved("1.1.1.1:443".parse().unwrap());
    row("casper refuses an address it did not resolve", r.is_err(), format!("{:?}", r.err().map(|e| e.to_string())));

    // And what the fetcher IS for still works.
    match fetch(net, tls, "https://example.com/") {
        Ok(f) => row("https fetch through casper + TLS", f.response.status == 200 && !f.response.body.is_empty(),
                      format!("status {} bytes {}", f.response.status, f.response.body.len())),
        Err(e) => row("https fetch through casper + TLS", false, format!("{e:?}")),
    }
    // Casper's OWN limit, not just ours: ask it to resolve on a port it was
    // never allowed.
    let r = net.0.lock().unwrap().resolve("example.com", 8443);
    row("casper refuses to resolve on a port outside its limit", r.is_err(), format!("{:?}", r.err().map(|e| e.to_string())));
    match fetch(net, tls, "https://example.com:8443/") {
        Err(navigator_fetch::FetchError::Refused(r)) => row("port outside 80/443 refused before connecting", true, r),
        other => row("port outside 80/443 refused before connecting", false, format!("{other:?}")),
    }

    // ★ Threat model §2.1, under capability mode: the address check sits
    // between casper's resolution and casper's connect. `localhost` is
    // resolved BY CASPER (from its hosts file) to loopback, so this row
    // proves the check reads the resolver's answer, not the URL's spelling.
    let refuse = |url: &str| {
        let mut c = Conversation::new(net, tls.clone(), Policy::default());
        match c.fetch(url) {
            Err(navigator_fetch::FetchError::NonPublicAddress { addr, range, .. }) => (true, format!("{addr} {range}")),
            other => (false, format!("{other:?}")),
        }
    };
    for url in ["http://localhost/", "http://127.0.0.1/", "http://169.254.169.254/latest/meta-data/",
                "http://[::1]/", "http://[::ffff:127.0.0.1]/", "http://10.0.0.1/", "http://2130706433/"] {
        let (ok, d) = refuse(url);
        row(&format!("non-public address refused: {url}"), ok, d);
    }
    // Control arm: the same check with the grant ADMITS loopback, so the
    // refusals above are the policy's doing and not a resolver failure.
    let mut granted = Conversation::new(net, tls.clone(), Policy { grant_private_network: true });
    match granted.resolve_checked("localhost", 80) {
        Ok(a) => row("control: the grant admits localhost (resolved by casper)", !a.is_empty(), format!("{a:?}")),
        Err(e) => row("control: the grant admits localhost (resolved by casper)", false, format!("{e}")),
    }
    let mut meta = Conversation::new(net, tls.clone(), Policy { grant_private_network: true });
    match meta.fetch("http://169.254.169.254/") {
        Err(navigator_fetch::FetchError::NonPublicAddress { range, .. }) =>
            row("metadata refused even under the grant", true, format!("{range}")),
        other => row("metadata refused even under the grant", false, format!("{other:?}")),
    }
    println!("{}", if fails == 0 { "M1 GATE: PASS" } else { "M1 GATE: FAIL" });
    if fails == 0 { 0 } else { 1 }
}
