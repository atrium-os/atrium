//! Privileged acceptance fixture for Fresco's existing PLAIN embedded slots.
//! Each pair of tokens arrives on two already-attested private launch channels.
use super::{control_line, expect, fail, query, Result, RENDER_UID};
use fresco_protocol::WmEnumerateReply;
use limen::{catalogue::SlotKind, daemon::Compositor};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

type Token = [u8; 16];
pub const APP_A: &str = "org.atrium.fresco.window-a";
pub const APP_B: &str = "org.atrium.fresco.window-b";
const BINDER_BIN: &str = "/usr/local/libexec/atrium/physical-view-bind";

fn token(s: &str) -> Result<Token> {
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("bad embed token".into());
    }
    let mut result = [0; 16];
    for (byte, part) in result.iter_mut().zip(s.as_bytes().chunks_exact(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(part)?, 16)?;
    }
    if result == [0; 16] {
        return Err("zero embed token".into());
    }
    Ok(result)
}

pub fn binder() -> Result<()> {
    // Portcullis uses this same account for Limen. This process has one
    // private request, no listening socket and no untrusted path arguments.
    let id =
        |opts: &[&str]| -> Result<String> { Ok(query("/usr/bin/id", opts)?.trim().to_owned()) };
    let uid = id(&["-u", "_limen"])?;
    let gid = id(&["-g", "_limen"])?;
    let groups = id(&["-G"])?;
    if uid == "0"
        || gid == "0"
        || id(&["-u"])? != uid
        || id(&["-ru"])? != uid
        || id(&["-g"])? != gid
        || id(&["-rg"])? != gid
        || groups.is_empty()
        || groups.split_whitespace().any(|g| g != gid)
    {
        return Err("wrong binder real/effective credentials or supplementary groups".into());
    }
    let mut chan = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let request = control_line(&mut chan)?;
    let mut display = limen::fresco::Frescod::new(limen::fresco::DEFAULT_SOCKET);
    match request
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["OPEN"] => {
            let display = display.open_embed(RENDER_UID)?;
            writeln!(chan, "FD")?;
            atrium_fdpass::send_fd(chan.as_raw_fd(), display.as_raw_fd())?;
        }
        ["BIND", parent, child] => {
            let (p, c) = display
                .bind(
                    token(parent)?,
                    token(child)?,
                    SlotKind::Plain,
                    Some([16., 40., 80., 60.]),
                    0,
                )
                .map_err(|why| fail(format!("frescod refused attachment: {why}")))?;
            writeln!(chan, "BOUND {p} {c}")?;
        }
        _ => return Err("unknown binder operation".into()),
    }
    Ok(())
}

use std::os::fd::AsFd;
fn invoke<T>(req: &str, result: impl FnOnce(&mut UnixStream) -> Result<T>) -> Result<T> {
    let (mut chan, child) = UnixStream::pair()?;
    let group = query("/usr/bin/id", &["-gn", "_limen"])?;
    let mut helper = Command::new("/usr/bin/timeout")
        .args([
            "-k",
            "1",
            "15",
            "/usr/sbin/chroot",
            "-u",
            "_limen",
            "-g",
            group.trim(),
            "-G",
            group.trim(),
            "/",
            BINDER_BIN,
            "--viewport-binder",
        ])
        .stdin(Stdio::from(OwnedFd::from(child)))
        .stdout(Stdio::null())
        .spawn()?;
    let answer = (|| {
        writeln!(chan, "{req}")?;
        result(&mut chan)
    })();
    drop(chan);
    let status = helper.wait()?;
    if !status.success() {
        return Err(fail(format!("private slot broker exited {status}")).into());
    }
    answer
}
pub fn pass_display(control: &mut UnixStream) -> Result<()> {
    let fd = invoke("OPEN", |c| {
        expect(c, "FD")?;
        Ok(atrium_fdpass::recv_fd(c.as_raw_fd())?)
    })?;
    atrium_fdpass::send_fd(control.as_raw_fd(), fd.as_raw_fd())?;
    Ok(())
}

fn wm() -> Result<WmEnumerateReply> {
    let mut c = fresco_client::Connection::connect("/atrium/sockets/fresco-wm/fresco-wm.sock")?;
    c.set_read_timeout(Some(Duration::from_secs(4)))?;
    Ok(c.wm_enumerate_all()?)
}
pub fn geometry() -> Result<String> {
    Ok(format_geometry(&wm()?))
}
fn format_geometry(w: &WmEnumerateReply) -> String {
    let mut rows = String::from("record\tid\tclient_or_parent\tuid\tx\ty\tw\th\n");
    for s in &w.surfaces {
        rows += &format!(
            "surface\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            s.surface_id, s.owner_app, s.owner_uid, s.rect.x, s.rect.y, s.rect.w, s.rect.h
        );
    }
    for [child, parent] in &w.embeds {
        rows += &format!("embed\t{child}\t{parent}\n");
    }
    rows
}

pub struct Teardown {
    baseline_surfaces: HashSet<u32>,
    baseline_embeds: HashSet<[u32; 2]>,
    bound: HashSet<u32>,
}

impl Teardown {
    pub fn begin(out: &Path) -> Result<Self> {
        let initial = wm()?;
        fs::write(out.join("geometry-baseline.tsv"), format_geometry(&initial))?;
        Ok(Self {
            baseline_surfaces: initial.surfaces.iter().map(|s| s.surface_id).collect(),
            baseline_embeds: initial.embeds.into_iter().collect(),
            bound: HashSet::new(),
        })
    }

    fn restored(&self, surfaces: impl Iterator<Item = u32>, embeds: &[[u32; 2]]) -> bool {
        surfaces
            .into_iter()
            .all(|id| self.baseline_surfaces.contains(&id) && !self.bound.contains(&id))
            && embeds.iter().all(|pair| {
                self.baseline_embeds.contains(pair)
                    && !pair.iter().any(|id| self.bound.contains(id))
            })
    }

    pub fn verify(&self, out: &Path) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let current = wm()?;
            fs::write(out.join("geometry-released.tsv"), format_geometry(&current))?;
            if self.restored(
                current.surfaces.iter().map(|s| s.surface_id),
                &current.embeds,
            ) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("fixture surfaces or attachments survived teardown; see geometry-baseline.tsv and geometry-released.tsv".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
// Only an accepted pair reaches the privileged slot operation. A false return
// is an owner mismatch; I/O or compositor failures propagate as errors.
fn bind_registered(
    registered: &[(Token, Token); 2],
    owner: usize,
    parent: &str,
    child: &str,
    uid: u32,
) -> Result<bool> {
    if registered.get(owner) != Some(&(token(parent)?, token(child)?)) {
        return Ok(false);
    }
    invoke(&format!("BIND {parent} {child}"), |ch| {
        expect(ch, &format!("BOUND {uid} {RENDER_UID}"))
    })?;
    Ok(true)
}

pub fn attach(
    out: &Path,
    cleanup: &mut Teardown,
    parents: [String; 2],
    children: [String; 2],
    uid: u32,
    jids: &[u32],
    generations: [u32; 2],
) -> Result<()> {
    let pairs = [
        (token(&parents[0])?, token(&children[0])?),
        (token(&parents[1])?, token(&children[1])?),
    ];
    if [pairs[0].0, pairs[0].1, pairs[1].0, pairs[1].1]
        .into_iter()
        .collect::<HashSet<_>>()
        .len()
        != 4
    {
        return Err("duplicate parent or child token".into());
    }
    let mut old = wm()?.embeds;
    if bind_registered(&pairs, 0, &parents[0], &children[1], uid)? || wm()?.embeds != old {
        return Err("foreign child changed the compositor attachment set".into());
    }
    let mut seen_parents = HashSet::new();
    let mut report=String::from("role\tapp_jid\tworker_jid\tgeneration\tparent_surface\tchild_surface\tparent_client\tparent_uid\tchild_uid\tapp_id\n");
    for i in 0..2 {
        if !bind_registered(&pairs, i, &parents[i], &children[i], uid)? {
            return Err("own attachment refused".into());
        }
        let current = wm()?;
        let added: Vec<_> = current
            .embeds
            .iter()
            .filter(|e| !old.contains(e))
            .copied()
            .collect();
        cleanup.bound.extend(added.iter().flatten().copied());
        let [pair] = added.as_slice() else {
            return Err("binding did not add exactly one visible global parent/child pair".into());
        };
        if !old.iter().all(|e| current.embeds.contains(e)) || !seen_parents.insert(pair[1]) {
            return Err("concurrent attachment change or reused parent".into());
        }
        let parent = current
            .surfaces
            .iter()
            .find(|s| s.surface_id == pair[1] && s.owner_uid == uid)
            .ok_or("bound parent absent from WM")?;
        report += &format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            ["a", "b"][i],
            jids[i],
            jids[i + 2],
            generations[i],
            pair[1],
            pair[0],
            parent.owner_app,
            uid,
            RENDER_UID,
            [APP_A, APP_B][i]
        );
        old = current.embeds;
    }
    fs::write(out.join("viewport-owners.tsv"), report)?;
    fs::write(
        out.join("attachment-control.txt"),
        "foreign_child_refused_before_bind=1\n",
    )?;
    Ok(())
}

/// The actual signed parents connect within their own mount namespaces.
pub fn attest_parent_mounts(out: &Path, parents: [&str; 2]) -> Result<()> {
    let mounts = query("/sbin/mount", &["-p"])?;
    fs::write(out.join("mounts-live.txt"), &mounts)?;
    for parent in parents {
        let sockets = format!("/var/lib/atrium/jails/{parent}/atrium/sockets");
        let expected = format!("{sockets}/fresco");
        let mut found = 0;
        for line in mounts.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 4 || !Path::new(fields[1]).starts_with(&sockets) {
                continue;
            }
            if fields[0] != "/atrium/sockets/fresco"
                || fields[1] != expected
                || fields[2] != "nullfs"
                || !fields[3].split(',').any(|opt| opt == "ro")
            {
                return Err(fail(format!(
                    "unexpected live display mount for {parent}: {line}"
                ))
                .into());
            }
            found += 1;
        }
        if found != 1 {
            return Err(fail(format!(
                "expected one live read-only Fresco directory for {parent}, got {found}"
            ))
            .into());
        }
    }
    Ok(())
}

pub fn barrier(out: &Path, published: &str, ack: &str) -> Result<()> {
    fs::write(out.join(published), b"ready\n")?;
    let until = Instant::now() + Duration::from_secs(150);
    while Instant::now() < until {
        if out.join(ack).try_exists()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(fail(format!(
        "waiting for viewer evidence marker {ack} timed out"
    ))
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn teardown_checks_top_level_and_both_ends_of_every_attachment() {
        let state = Teardown {
            baseline_surfaces: [1, 2].into_iter().collect(),
            baseline_embeds: [[3, 1]].into_iter().collect(),
            bound: [7, 8].into_iter().collect(),
        };
        assert!(state.restored([1, 2].into_iter(), &[[3, 1]]));
        assert!(!state.restored([1, 8].into_iter(), &[]));
        assert!(!state.restored([7].into_iter(), &[]));
        assert!(!state.restored([1].into_iter(), &[[7, 1]]));
        assert!(!state.restored([1].into_iter(), &[[3, 8]]));
        // A failed bind can change WM state before it can return any IDs.
        assert!(!state.restored([9].into_iter(), &[]));
        assert!(!state.restored([1].into_iter(), &[[10, 9]]));
    }

    #[test]
    fn foreign_pair_is_refused_before_the_privileged_helper_is_contacted() {
        let one = "01".repeat(16);
        let two = "02".repeat(16);
        let three = "03".repeat(16);
        let four = "04".repeat(16);
        let pairs = [
            (token(&one).unwrap(), token(&two).unwrap()),
            (token(&three).unwrap(), token(&four).unwrap()),
        ];
        assert!(!bind_registered(&pairs, 0, &one, &four, 1234).unwrap());
        assert!(!bind_registered(&pairs, 1, &one, &two, 1234).unwrap());
        assert!(bind_registered(&pairs, 1, "bad", &two, 1234).is_err());
        assert!(token(&"00".repeat(16)).is_err());
    }
}
