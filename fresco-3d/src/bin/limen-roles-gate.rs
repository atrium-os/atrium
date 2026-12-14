//! Signed parent and providers for the commissioned Limen identity gate.

#![deny(clippy::undocumented_unsafe_blocks)]
use fresco_client::{Connection, Event};
use fresco_protocol::WindowHints;
use limen::client::{Child, Error, Parent};
use limen::daemon::Launcher;
use limen::proto::{refusal, ChildEvent, ParentEvent};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const WAIT: Duration = Duration::from_secs(15);
const PREFIX: &str = "org.atrium.limen.probe-";

fn wire<T>(result: std::result::Result<T, Error>) -> Result<T> {
    result.map_err(|e| format!("Limen: {e:?}").into())
}

fn own_ids() -> (u32, u32, u32) {
    // SAFETY: process and credential queries do not dereference arguments.
    unsafe { (std::process::id(), libc::getuid(), libc::geteuid()) }
}

fn token(conn: &mut Connection, child: bool) -> Result<[u8; 16]> {
    conn.set_read_timeout(Some(WAIT))?;
    let id = conn.window_create(
        96,
        64,
        "Limen provider check",
        WindowHints {
            embed_pending: child,
            ..Default::default()
        },
    )?;
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or("window token timeout")?;
        match conn.wait_event(Some(left))? {
            Some(Event::EmbedToken { window_id, token }) if window_id == id => return Ok(token),
            None => return Err("missing window token".into()),
            _ => {}
        }
    }
}

fn parent() -> Result<()> {
    let mut desktop = Connection::connect("/atrium/sockets/fresco/fresco.sock")?;
    let parent_window = token(&mut desktop, false)?;
    let mut parent = wire(Parent::connect())?;
    let mut embeds = Vec::new();
    for (lane, x) in [("fixed", 0.), ("instance", 40.)] {
        let embed = wire(parent.request_plugin(parent_window, &format!("{PREFIX}{lane}")))?;
        wire(parent.place(embed, Some([x, 1., 32., 24.])))?;
        let mut attached = false;
        let mut identity = None;
        let deadline = Instant::now() + WAIT;
        while !attached || identity.is_none() {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or("provider timed out")?;
            match wire(parent.poll(left))? {
                Some(ParentEvent::Attached { embed: e }) if e == embed => attached = true,
                Some(ParentEvent::Message { embed: e, bytes })
                    if e == embed && bytes.len() == 12 =>
                {
                    identity = Some(bytes)
                }
                Some(ParentEvent::ChildLost { embed: e }) if e == embed => {
                    return Err("child exited early".into())
                }
                None => return Err("missing provider evidence".into()),
                _ => {}
            }
        }
        let bytes = identity.ok_or("missing identity")?;
        let ids: Vec<_> = bytes
            .chunks_exact(4)
            .map(|b| b.try_into().map(u32::from_le_bytes))
            .collect::<std::result::Result<_, _>>()?;
        let [pid, uid, euid] = ids.as_slice() else {
            return Err("invalid provider report".into());
        };
        if *pid == 0 || *uid == 0 || uid != euid {
            return Err("invalid provider credentials".into());
        }
        println!("ATTACHED {lane} {embed:016x} {pid} {uid} {euid}");
        embeds.push(embed);
    }
    if !matches!(
        parent.request_plugin(parent_window, &format!("{PREFIX}missing")),
        Err(Error::Refused(refusal::LAUNCH_FAILED))
    ) {
        return Err("expected missing-account launch refusal".into());
    }
    if !matches!(
        parent.request_app_settings(parent_window, &format!("{PREFIX}instance"), "personal"),
        Err(Error::Refused(refusal::NO_PANE))
    ) {
        return Err("unexpected settings authorization".into());
    }
    println!("LIVE_PARENT_READY");
    io::stdout().flush()?;
    wait_release()?;
    for embed in embeds {
        wire(parent.detach(embed))?;
    }
    Ok(())
}

fn wait_release() -> Result<()> {
    let mut b = [0; 1];
    io::stdin().read_exact(&mut b)?;
    if b != [b'Q'] {
        return Err("unexpected release".into());
    }
    Ok(())
}

fn provider() -> Result<()> {
    let (mut child, fd) = wire(Child::embedded())?;
    let mut display = Connection::wrap(fd)?;
    let window = token(&mut display, true)?;
    let Some(ChildEvent::Attach { embed, .. }) = wire(child.poll(WAIT))? else {
        return Err("no Limen attach".into());
    };
    wire(child.ready(embed, window))?;
    let (pid, uid, euid) = own_ids();
    let ids = [pid, uid, euid]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    wire(child.emit(embed, ids))?;
    let end = Instant::now() + Duration::from_secs(90);
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        if let Some(ChildEvent::Detaching { .. }) = wire(child.poll(left))? {
            return Ok(());
        }
    }
    Err("parent never released provider".into())
}

fn direct(missing: bool, expected_caller: u32, expected_provider: u32) -> Result<()> {
    let (_, ruid, euid) = own_ids();
    if ruid != expected_caller || euid != ruid || ruid == 0 {
        return Err("incorrect probe caller".into());
    }
    let (mut observer, channel) = UnixStream::pair()?;
    observer.set_read_timeout(Some(WAIT))?;
    let mut launcher = limen::launch::Portcullis::new("_limen");
    let embed = 0xf600000000000000 | u64::from(std::process::id());
    let lane = if missing { "missing" } else { "direct" };
    let got = launcher.launch(&format!("{PREFIX}{lane}"), embed, channel);
    if missing {
        let reason = got
            .err()
            .ok_or("unknown account obtained launch authority")?;
        if observer.read(&mut [0])? != 0 {
            return Err("unexpected provider bytes".into());
        }
        println!("DIRECT_DENIED {embed:016x} {reason}");
        return Ok(());
    }
    let uid = got.map_err(io::Error::other)?;
    let mut r = [0; 12];
    observer.read_exact(&mut r)?;
    let pid = u32::from_le_bytes(r[..4].try_into()?);
    if uid != expected_provider || r[4..8] != uid.to_le_bytes() || r[8..] != uid.to_le_bytes() {
        return Err("no-parent authority differs from provider credentials".into());
    }
    println!("ATTACHED direct {embed:016x} {pid} {uid} {uid}");
    io::stdout().flush()?;
    wait_release()?;
    launcher.end(embed);
    Ok(())
}

fn check_rules(path: &str) -> Result<()> {
    let policy = portcullis_policy::Policy::load_system_required(std::path::Path::new(path))?;
    for (lane, account) in [
        ("fixed", "_limenfixture"),
        ("direct", "_limenfixture"),
        ("missing", "_limennosuch"),
    ] {
        let id = format!("{PREFIX}{lane}");
        let rule = policy.workers.get(&id).ok_or("missing probe rule")?;
        if rule.run_as != account
            || rule.callers != ["_limen"]
            || !rule.caller_apps.is_empty()
            || rule.per_instance
            || rule.concurrent != Some(1)
        {
            return Err("unexpected probe authority".into());
        }
    }
    if ["instance", "parent"]
        .iter()
        .any(|lane| policy.workers.contains_key(&format!("{PREFIX}{lane}")))
    {
        return Err("unexpected local override for the registry-backed probe".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    let exe = std::env::current_exe()?;
    let entry = exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("missing entry")?;
    match entry {
        "identity-parent" => parent(),
        "identity-fixed" | "identity-instance" => provider(),
        "identity-direct" => {
            let owned: OwnedFd = io::stdin().as_fd().try_clone_to_owned()?;
            let mut s = UnixStream::from(owned);
            s.set_read_timeout(Some(Duration::from_secs(90)))?;
            let (pid, uid, euid) = own_ids();
            for id in [pid, uid, euid] {
                s.write_all(&id.to_le_bytes())?;
            }
            let _ = s.read(&mut [0])?;
            Ok(())
        }
        "identity-missing" => Err("missing-account provider was started".into()),
        _ => match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
            [mode, path] if mode == "validate-rules" => check_rules(path),
            [mode, uid, provider] if mode == "direct" || mode == "missing" => {
                direct(mode == "missing", uid.parse()?, provider.parse()?)
            }
            _ => Err("expected signed fixture entry or direct|missing UID PROVIDER_UID".into()),
        },
    }
}
