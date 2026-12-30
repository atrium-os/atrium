//! ludus-gate-host NEW_OUTPUT_DIRECTORY
//!
//! The trusted supervisor of the Ludus jail gate, run as root in a
//! disposable, commissioned Atrium guest (scripts/ludus-jail-gate.sh installs
//! the bundles first). It stands where the system will: it launches two
//! signed games and a signed worker for each through Portcullis, so that
//! each of the four runs in its own jail; tells each worker whose it is and
//! hands it that game's cooked assets as a read-only directory descriptor;
//! and gives each game nothing but its end of a scene channel.
//!
//! It then checks what the jails are (distinct, the expected users, a memory
//! ceiling each), lets both games play, kills the first in mid-game, and
//! requires the second to finish with the right result, the first one's
//! worker to end by itself, and every jail to be gone afterwards.
//!
//! With `LUDUS_GATE_DISPLAY` naming a directory that holds a headless
//! compositor's `activation.sock`, `wm.sock`, `inject.sock` and `screen.png`, it also does
//! what Limen does for an embedded view: it gets each worker a compositor
//! connection that can only open windows waiting to be embedded, binds each
//! worker's window into its game's window, and keeps the screen as it was
//! with both games showing and after one was killed. In that run no script
//! moves the ball: the supervisor clicks a crate in the second game's scene,
//! which is the worker's window, and presses a key there, and the game must
//! say what was clicked; then it clicks the game's own window and holds
//! the right arrow key through the compositor's input socket, so the
//! game's result is right only if the key reached the game.
//!
//! `--keep DIRECTORY NAME` only keeps the screen, for a game the gate runs
//! some other way; `--push DIRECTORY NAME` holds the up arrow on the topmost
//! window for a few seconds and keeps what the screen showed meanwhile.
//!
//! It mirrors `fresco-3d-gate-host`, which does this for the diagnostic
//! worker.

#![deny(clippy::undocumented_unsafe_blocks)]
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const WORKER: &str = "org.atrium.ludus.worker";
const GAME_A: &str = "org.atrium.ludus.yard-a";
const GAME_B: &str = "org.atrium.ludus.yard-b";
/// `_fresco-render`, the user scene workers run as.
const RENDER_UID: u32 = 65011;
/// The ceilings the bundles' manifests ask for, in MiB.
const WORKER_CAP_MB: u64 = 2048;
const GAME_CAP_MB: u64 = 256;
const SCENE_BYTES: u64 = 64 << 20;
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const O_DIRECTORY: i32 = 0x0002_0000;
/// The scene's frame, and where the game's window keeps a place for it, in
/// the window's points (`ludus::play`'s margins).
const SCENE: (u32, u32) = (320, 180);
const SCENE_AT: [f32; 2] = [16.0, 40.0];
/// How long the compositor is given to put a held frame on its screen.
const SETTLE: Duration = Duration::from_millis(2500);
/// How often and how many times the screen is looked at while a key is held.
const LOOK_EVERY: Duration = Duration::from_millis(500);
const LOOKS: usize = 10;
/// Where the second game's window is on the screen (its bundle's `window`
/// file), and the right arrow key's HID usage.
const GAME_B_AT: (u32, u32) = (440, 60);
const KEY_RIGHT: u16 = 0x4f;
const KEY_UP: u16 = 0x52;
/// Where the yard's fixed camera sees the middle of `crate-a`, at rest at
/// (3, 0.5, 0), in the scene's frame.
const CRATE_AT: (u32, u32) = (224, 92);

/// The headless compositor of a display run: its private sockets and its
/// picture of the screen.
struct Screen {
    dir: std::path::PathBuf,
}
impl Screen {
    fn from_env() -> Option<Self> {
        std::env::var_os("LUDUS_GATE_DISPLAY").map(|dir| Self { dir: dir.into() })
    }
    fn binder(&self) -> limen::fresco::Frescod {
        limen::fresco::Frescod::new(self.dir.join("activation.sock"))
    }
    /// Act as the seat's keyboard and pointer: one line a step, as the
    /// headless compositor's input socket takes them.
    fn input(&self, lines: &[String]) -> Result<()> {
        let mut socket = UnixStream::connect(self.dir.join("inject.sock"))?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        for line in lines {
            writeln!(socket, "{line}")?;
        }
        Ok(())
    }
    /// Keep the screen as it is now, and what is on it.
    fn keep(&self, out: &Path, name: &str) -> Result<()> {
        std::thread::sleep(SETTLE);
        fs::copy(self.dir.join("screen.png"), out.join(format!("screen-{name}.png")))?;
        let mut wm = fresco_client::Connection::connect(self.dir.join("wm.sock"))?;
        wm.set_read_timeout(Some(Duration::from_secs(4)))?;
        let all = wm.wm_enumerate_all()?;
        let mut rows = String::from("record\tid\towner_or_parent\tuid\tx\ty\tw\th\n");
        for s in &all.surfaces {
            rows += &format!(
                "surface\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                s.surface_id, s.owner_app, s.owner_uid, s.rect.x, s.rect.y, s.rect.w, s.rect.h
            );
        }
        for [child, parent] in &all.embeds {
            rows += &format!("embed\t{child}\t{parent}\n");
        }
        fs::write(out.join(format!("geometry-{name}.tsv")), rows)?;
        Ok(())
    }
    /// Give the keyboard to the widest window or to the narrowest, as the
    /// window manager does when one is pressed; this display has none.
    fn focus(&self, which: &str) -> Result<()> {
        let mut wm = fresco_client::Connection::connect(self.dir.join("wm.sock"))?;
        wm.set_read_timeout(Some(Duration::from_secs(4)))?;
        let all = wm.wm_enumerate_all()?.surfaces;
        let found = match which {
            "widest" => all.iter().max_by_key(|s| s.rect.w),
            "narrowest" => all.iter().min_by_key(|s| s.rect.w),
            _ => return Err("the widest window or the narrowest".into()),
        };
        let focus = found.ok_or("no window is shown")?.surface_id;
        // Naming no window leaves each where it is.
        wm.wm_declare_layout(&fresco_protocol::WmDeclareLayoutPayload { slots: Vec::new(), focus, focus_cause: fresco_protocol::focus_cause::POINTER })?;
        // Answered after the layout is taken.
        wm.wm_enumerate_all()?;
        println!("LUDUS_GATE the {which} window has the keys: {focus}");
        Ok(())
    }
    /// Press a key and let it go.
    fn press(&self, key: &str) -> Result<()> {
        let usage = match key {
            "enter" => 0x28,
            "escape" => 0x29,
            "space" => 0x2c,
            "up" => KEY_UP,
            _ => return Err("the key enter, escape, space or up".into()),
        };
        self.input(&[format!("KEY {usage} 1"), format!("KEY {usage} 0")])
    }
    /// Hold the up arrow, and keep the screen again and again meanwhile. The
    /// key is let go whether or not a picture could be kept.
    fn push(&self, out: &Path, name: &str) -> Result<()> {
        self.input(&[format!("KEY {KEY_UP} 1")])?;
        // A guest without a processor of its own is slow; some checks hold
        // the key so many times as long.
        let times = std::env::var("LUDUS_GATE_HOLD").ok().and_then(|n| n.parse().ok()).unwrap_or(1).clamp(1, 10);
        let kept = (0..LOOKS).try_for_each(|look| {
            std::thread::sleep(LOOK_EVERY * times);
            fs::copy(self.dir.join("screen.png"), out.join(format!("pushed-{name}-{look}.png"))).map(|_| ())
        });
        self.input(&[format!("KEY {KEY_UP} 0")])?;
        Ok(kept?)
    }
}

fn embed_token(hex: &str) -> Result<[u8; 16]> {
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("bad embed token".into());
    }
    let token = u128::from_str_radix(hex, 16)?.to_be_bytes();
    if token == [0; 16] {
        return Err("zero embed token".into());
    }
    Ok(token)
}

fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

fn query(bin: &str, args: &[&str]) -> Result<String> {
    let q = Command::new("/usr/bin/timeout").args(["-k", "1", "8", bin]).args(args).output()?;
    if !q.status.success() {
        return Err(fail(format!("{bin} {args:?}: {} {}", q.status, String::from_utf8_lossy(&q.stderr))).into());
    }
    Ok(String::from_utf8(q.stdout)?)
}

/// One line from a control socket, bounded in length and in time.
fn control_line(stream: &mut UnixStream, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut line = Vec::new();
    loop {
        let left = deadline.checked_duration_since(Instant::now()).ok_or("control line timed out")?;
        stream.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(String::from_utf8(line)?);
        }
        if line.len() >= 512 {
            return Err("control line is too long".into());
        }
        line.push(byte[0]);
    }
}

struct Job {
    child: Child,
    control: UnixStream,
    /// The jail's name, as Portcullis makes it from the bundle and instance.
    name: String,
    program: &'static str,
    uid: u32,
    cap_mb: u64,
}
impl Drop for Job {
    fn drop(&mut self) {
        // Killing the local portcullis exec client closes its launch socket;
        // portcullisd reaps the jail. Disappearance is checked separately.
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Launch `bundle` through Portcullis as `caller`. The program in the jail
/// gets `wire` as its standard input and a control socket as its standard
/// output.
fn launch(
    bundle: &str,
    program: &'static str,
    caller: &str,
    uid: u32,
    cap_mb: u64,
    tag: &str,
    wire: UnixStream,
    logs: &Path,
) -> Result<Job> {
    let group = query("/usr/bin/id", &["-gn", caller])?;
    let group = group.trim();
    let (control, child_control) = UnixStream::pair()?;
    control.set_write_timeout(Some(CALL_TIMEOUT))?;
    let child = Command::new("/usr/sbin/chroot")
        .args(["-u", caller, "-g", group, "-G", group, "/", "/usr/local/bin/portcullis", "exec", "--daemon"])
        .args(["--instance", tag, "--require-memory-limit", bundle])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("USER", caller)
        .env("LOGNAME", caller)
        .stdin(Stdio::from(OwnedFd::from(wire)))
        .stdout(Stdio::from(OwnedFd::from(child_control)))
        .stderr(Stdio::from(File::create(logs.join(format!("{tag}.log")))?))
        .spawn()?;
    Ok(Job { child, control, name: format!("app-{}--{tag}", bundle.replace('.', "-")), program, uid, cap_mb })
}

fn jid(job: &Job) -> Option<u32> {
    let out = query("/usr/sbin/jls", &["-j", &job.name, "jid", "name", "path"]).ok()?;
    let parts: Vec<_> = out.split_whitespace().collect();
    if parts.len() != 3 || parts[1] != job.name || parts[2] != format!("/var/lib/atrium/jails/{}", job.name) {
        return None;
    }
    parts[0].parse().ok().filter(|v| *v != 0)
}

/// Wait until every job's program is alive in a jail of its own, as its
/// expected user, under its memory ceiling. Appends what it saw to `output`.
fn attest(jobs: &[&Job], output: &Path, label: &str) -> Result<Vec<u32>> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    while Instant::now() < deadline {
        let Some(jids) = jobs.iter().map(|j| jid(j)).collect::<Option<Vec<_>>>() else {
            std::thread::sleep(Duration::from_millis(150));
            continue;
        };
        if jids.iter().collect::<HashSet<_>>().len() != jobs.len() {
            return Err("two programs share a jail".into());
        }
        let ps = query("/bin/ps", &["-axo", "jid,uid,ruid,ucomm"])?;
        let mut record = String::new();
        let mut found = true;
        for (job, id) in jobs.iter().zip(&jids) {
            let alive = ps.lines().any(|l| {
                let f: Vec<_> = l.split_whitespace().collect();
                f.len() == 4
                    && f[0].parse() == Ok(*id)
                    && f[1].parse() == Ok(job.uid)
                    && f[2].parse() == Ok(job.uid)
                    && f[3] == job.program
            });
            if !alive {
                found = false;
                break;
            }
            let subject = format!("jail:{}", job.name);
            let rules = query("/usr/bin/rctl", &[&subject])?;
            let rss = format!("{subject}:memoryuse:sigkill={}", job.cap_mb << 20);
            if !rules.lines().any(|line| line.split('/').next() == Some(rss.as_str())) {
                return Err(fail(format!("{} lacks its memory ceiling: {rules}", job.name)).into());
            }
            record += &format!("{label} {} jid={id} uid={} program={} cap_mb={}\n", job.name, job.uid, job.program, job.cap_mb);
        }
        if found {
            let mut file = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(output.join("attested.txt"))?;
            file.write_all(record.as_bytes())?;
            fs::write(output.join(format!("jails-{label}.txt")), query("/usr/sbin/jls", &["jid", "name", "path"])?)?;
            fs::write(output.join(format!("processes-{label}.txt")), ps)?;
            return Ok(jids);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(fail(format!("timed out waiting for the {label} programs to be alive in their jails")).into())
}

/// Tell a waiting worker whose it is, and hand it `game`'s installed assets.
/// Returns the adapter it says it draws with.
fn start_worker(worker: &mut Job, game: &str, screen: Option<&Screen>) -> Result<(String, Option<[u8; 16]>)> {
    let mut bytes = [0u8; 20];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let token: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    let generation = u32::from_ne_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]).max(1);
    match screen {
        None => writeln!(worker.control, "START {token} {generation} {SCENE_BYTES} assets")?,
        Some(_) => {
            writeln!(worker.control, "START {token} {generation} {SCENE_BYTES} assets display {}x{}", SCENE.0, SCENE.1)?
        }
    }
    let asked = control_line(&mut worker.control, CALL_TIMEOUT)?;
    if asked != "SEND_ASSETS" {
        return Err(fail(format!("{}: expected SEND_ASSETS, got {asked:?}", worker.name)).into());
    }
    // The installed bundle is what Opifex verified. Read-only, and a
    // directory or nothing.
    let assets = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY)
        .open(format!("/var/lib/atrium/apps/{game}/assets"))?;
    atrium_fdpass::send_fd(worker.control.as_raw_fd(), assets.as_raw_fd())?;
    let embed = match screen {
        None => None,
        Some(screen) => {
            let asked = control_line(&mut worker.control, CALL_TIMEOUT)?;
            if asked != "SEND_DISPLAY" {
                return Err(fail(format!("{}: expected SEND_DISPLAY, got {asked:?}", worker.name)).into());
            }
            // A connection whose windows belong to the worker's user and
            // stay hidden until bound.
            let display = screen.binder().open_embed(RENDER_UID)?;
            atrium_fdpass::send_fd(worker.control.as_raw_fd(), display.as_raw_fd())?;
            let said = control_line(&mut worker.control, CALL_TIMEOUT)?;
            let hex = said.strip_prefix("EMBED ").ok_or_else(|| fail(format!("{}: expected EMBED, got {said:?}", worker.name)))?;
            Some(embed_token(hex)?)
        }
    };
    let ready = control_line(&mut worker.control, CALL_TIMEOUT)?;
    match ready.strip_prefix("READY ") {
        Some(adapter) if !adapter.is_empty() => Ok((adapter.to_owned(), embed)),
        _ => Err(fail(format!("{}: expected READY, got {ready:?}", worker.name)).into()),
    }
}

/// Wait for every named jail, its directory and its mounts to be gone.
fn cleared(names: &[String], out: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut left = Vec::new();
    while Instant::now() < deadline {
        left.clear();
        let list = query("/usr/sbin/jls", &["-d", "name"])?;
        let mounts = query("/sbin/mount", &["-p"])?;
        for name in names {
            if list.lines().any(|l| l.trim() == name) {
                left.push(name.clone());
            }
            for parent in ["/var/lib/atrium/jails", "/var/run/portcullis-exec"] {
                let root = Path::new(parent).join(name);
                match fs::symlink_metadata(&root) {
                    Ok(_) => left.push(root.display().to_string()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
                for target in mounts.lines().filter_map(|l| l.split_whitespace().nth(1)) {
                    if Path::new(target).starts_with(&root) {
                        left.push(target.to_owned());
                    }
                }
            }
        }
        fs::write(out.join("jails-after-including-dying.txt"), &list)?;
        fs::write(out.join("mounts-after.txt"), &mounts)?;
        if left.is_empty() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(fail(format!("gate resources survived teardown: {left:?}")).into())
}

/// Read a game's report to its end: `name value...` lines until it closes.
fn report(game: &mut Job, out: &Path, tag: &str, screen: Option<&Screen>) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    // A game that never finishes is a failure, not a wait.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let left = deadline.checked_duration_since(Instant::now()).ok_or("the game did not finish")?;
        match control_line(&mut game.control, left) {
            // A later hold: the game is still and its last frame is drawn.
            Ok(line) if line.starts_with("holding ") => {
                if let Some(screen) = screen {
                    // The player lets go; the game reads it on its next frame.
                    screen.input(&[format!("KEY {KEY_RIGHT} 0")])?;
                    screen.keep(out, "after")?;
                }
                game.control.write_all(b"GO\n")?;
            }
            Ok(line) => lines.push(line),
            Err(_) => break,
        }
        if lines.len() > 256 {
            return Err("the game's report is too long".into());
        }
    }
    fs::write(out.join(format!("report-{tag}.txt")), lines.join("\n") + "\n")?;
    Ok(lines)
}

fn value(report: &[String], name: &str) -> Result<Vec<f64>> {
    let rest = report
        .iter()
        .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(' ')))
        .ok_or_else(|| fail(format!("the game's report has no `{name}`")))?;
    Ok(rest.split(' ').map(str::parse).collect::<std::result::Result<_, _>>()?)
}

fn main() -> Result<()> {
    let out = std::env::args_os().nth(1).ok_or("usage: ludus-gate-host NEW_OUTPUT_DIRECTORY | --keep|--push|--focus|--press DIRECTORY NAME")?;
    if out == "--keep" || out == "--push" || out == "--focus" || out == "--press" {
        let mut rest = std::env::args_os().skip(2);
        let (Some(dir), Some(name)) = (rest.next(), rest.next()) else {
            return Err("usage: ludus-gate-host --keep|--push|--focus|--press DIRECTORY NAME".into());
        };
        let name = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_alphanumeric())).ok_or("bad name")?;
        let screen = Screen::from_env().ok_or("LUDUS_GATE_DISPLAY is not set")?;
        return match out.to_str() {
            Some("--keep") => screen.keep(Path::new(&dir), name),
            Some("--focus") => screen.focus(name),
            Some("--press") => screen.press(name),
            _ => screen.push(Path::new(&dir), name),
        };
    }
    let out = Path::new(&out);
    fs::DirBuilder::new().mode(0o700).create(out)?;
    let app_uid: u32 = query("/usr/bin/id", &["-u", "atriumdev"])?.trim().parse()?;
    if app_uid == 0 || app_uid == RENDER_UID {
        return Err("unexpected application user".into());
    }
    let mut entropy = [0; 4];
    File::open("/dev/urandom")?.read_exact(&mut entropy)?;
    let nonce = u32::from_ne_bytes(entropy);
    let tag = |role: &str| format!("l{nonce:08x}{role}");

    // Workers first: each waits on its control socket, having drawn nothing.
    let (wire_wa, wire_ga) = UnixStream::pair()?;
    let (wire_wb, wire_gb) = UnixStream::pair()?;
    let mut worker_a = launch(WORKER, "ludus-worker", "_frescod", RENDER_UID, WORKER_CAP_MB, &tag("wa"), wire_wa, out)?;
    let mut worker_b = launch(WORKER, "ludus-worker", "_frescod", RENDER_UID, WORKER_CAP_MB, &tag("wb"), wire_wb, out)?;
    attest(&[&worker_a, &worker_b], out, "workers")?;
    let screen = Screen::from_env();
    let (adapter_a, embed_a) = start_worker(&mut worker_a, GAME_A, screen.as_ref())?;
    let (adapter_b, embed_b) = start_worker(&mut worker_b, GAME_B, screen.as_ref())?;
    fs::write(out.join("adapters.txt"), format!("a {adapter_a}\nb {adapter_b}\n"))?;
    println!("LUDUS_GATE workers ready: a on {adapter_a}; b on {adapter_b}");

    // Games next. Each opens its level and then holds at frame 0 until told
    // to go, so that all four jails are alive together when attested.
    // With no window manager in this gate the compositor sends keys to the
    // topmost window, the one opened last: the second game is started only
    // once the first has its window, so the key below is the second's.
    let open = |game: &mut Job, embed: Option<[u8; 16]>| -> Result<()> {
        if let (Some(screen), Some(child)) = (screen.as_ref(), embed) {
            use limen::daemon::Compositor;
            let said = control_line(&mut game.control, CALL_TIMEOUT)?;
            let hex = said.strip_prefix("window ").ok_or_else(|| fail(format!("{}: expected `window`, got {said:?}", game.name)))?;
            // SCENE is a few hundred points, exact in an f32.
            let place = [SCENE_AT[0], SCENE_AT[1], SCENE.0 as f32, SCENE.1 as f32];
            let owners = screen
                .binder()
                .bind(embed_token(hex)?, child, limen::catalogue::SlotKind::Plain, Some(place), 0)
                .map_err(|why| fail(format!("the compositor refused to bind {}'s scene: {why}", game.name)))?;
            if owners != (app_uid, RENDER_UID) {
                return Err(fail(format!("{}: bound windows belong to {owners:?}", game.name)).into());
            }
        }
        let line = control_line(&mut game.control, CALL_TIMEOUT)?;
        if line != "holding 0" {
            return Err(fail(format!("{}: expected `holding 0`, got {line:?}", game.name)).into());
        }
        Ok(())
    };
    let mut game_a = launch(GAME_A, "yard", "atriumdev", app_uid, GAME_CAP_MB, &tag("ga"), wire_ga, out)?;
    open(&mut game_a, embed_a)?;
    let mut game_b = launch(GAME_B, "yard", "atriumdev", app_uid, GAME_CAP_MB, &tag("gb"), wire_gb, out)?;
    open(&mut game_b, embed_b)?;
    let jids = attest(&[&worker_a, &worker_b, &game_a, &game_b], out, "all")?;
    println!("LUDUS_GATE four jails attested: {jids:?}");
    let names: Vec<String> = [&worker_a, &worker_b, &game_a, &game_b].iter().map(|j| j.name.clone()).collect();

    // Go. A plays for a very long time; it is killed while B plays.
    game_a.control.write_all(b"GO\n")?;
    game_b.control.write_all(b"GO\n")?;
    if let Some(screen) = screen.as_ref() {
        // Both hold again at the same frame of the same play, so the two
        // scenes on the screen must be the same picture.
        for game in [&mut game_a, &mut game_b] {
            let line = control_line(&mut game.control, CALL_TIMEOUT)?;
            if line != "holding 120" {
                return Err(fail(format!("{}: expected `holding 120`, got {line:?}", game.name)).into());
            }
        }
        screen.keep(out, "both")?;
        println!("LUDUS_GATE both scenes bound into their games' windows and the screen kept");
        // The player clicks the crate in the second game's scene. The press
        // goes to the worker's window, and so does the key after it; the
        // game hears of both from its worker.
        let (left, top) = (GAME_B_AT.0 + SCENE_AT[0] as u32, GAME_B_AT.1 + SCENE_AT[1] as u32);
        game_b.control.write_all(b"K?\n")?;
        screen.input(&[
            format!("MOVE {} {}", left + CRATE_AT.0, top + CRATE_AT.1),
            "BTN 1 1".into(),
            "BTN 1 0".into(),
        ])?;
        let said = control_line(&mut game_b.control, CALL_TIMEOUT)
            .map_err(|e| fail(format!("the click in the scene did not reach the second game: {e}")))?;
        if !(said.starts_with("clicked ") && said.ends_with(" crate-a")) {
            return Err(fail(format!("{}: expected `clicked X Y crate-a`, got {said:?}", game_b.name)).into());
        }
        // A press and its release while the game holds still, so that this
        // key moves nothing.
        screen.input(&[format!("KEY {KEY_UP} 1"), format!("KEY {KEY_UP} 0")])?;
        let key = control_line(&mut game_b.control, CALL_TIMEOUT)
            .map_err(|e| fail(format!("the key over the scene did not reach the second game: {e}")))?;
        if key != "seen key" {
            return Err(fail(format!("{}: expected `seen key`, got {key:?}", game_b.name)).into());
        }
        println!("LUDUS_GATE the second game was told of a click in its scene ({said}) and of the key after it");
        // Then the second game's own window, in its frame above
        // the scene (the press goes there; which window has the keys is the
        // window manager's to say, and here it is the topmost), and holds
        // the right arrow. Nothing else moves the ball
        // in this run: no script presses a button.
        screen.input(&[
            format!("MOVE {} {}", GAME_B_AT.0 + 100, GAME_B_AT.1 + 20),
            "BTN 1 1".into(),
            "BTN 1 0".into(),
            format!("KEY {KEY_RIGHT} 1"),
        ])?;
        println!("LUDUS_GATE a key was pressed at the compositor with the second game's window on top");
        // The second game stays where it is until the key is in its
        // window: how long the compositor takes must not be part of the
        // play. A key that never arrives ends the run here, saying so.
        let pressed = Instant::now();
        game_b.control.write_all(b"K?\n")?;
        let said = control_line(&mut game_b.control, CALL_TIMEOUT)
            .map_err(|e| fail(format!("the key did not reach the second game's window: {e}")))?;
        if said != "seen key" {
            return Err(fail(format!("{}: expected `seen key`, got {said:?}", game_b.name)).into());
        }
        println!("LUDUS_GATE the key reached the second game's window after {} ms", pressed.elapsed().as_millis());
        game_a.control.write_all(b"GO\n")?;
        game_b.control.write_all(b"GO\n")?;
    }
    std::thread::sleep(Duration::from_millis(300));
    let a_name = game_a.name.clone();
    drop(game_a);
    println!("LUDUS_GATE game a killed in mid-game");

    let b = report(&mut game_b, out, "b", screen.as_ref())?;
    let (ball, crate_a) = (value(&b, "at ball")?, value(&b, "at crate-a")?);
    let (commits, shown, presented) = (value(&b, "commits")?, value(&b, "shown")?, value(&b, "presented")?);
    let (open, end) = (value(&b, "device-bytes-at-open")?, value(&b, "device-bytes-at-end")?);
    let right = ball.len() == 3
        && ball[0] > 1.5
        && (ball[1] - 0.5).abs() < 0.01
        && crate_a.first().is_some_and(|x| *x > 3.05)
        && shown == commits
        && presented.first().is_some_and(|p| *p >= 1.0)
        && open == end
        && open.first().is_some_and(|bytes| *bytes > 0.0);
    if !right {
        return Err(fail(format!("game b's result is wrong after a was killed: {b:?}")).into());
    }
    println!("LUDUS_GATE game b finished correctly: ball at {ball:?}, {commits:?} commits");

    // Each worker ends by itself when its owner is gone, cleanly.
    for (role, worker) in [("a", &mut worker_a), ("b", &mut worker_b)] {
        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            if let Some(status) = worker.child.try_wait()? {
                fs::write(out.join(format!("worker-{role}-exit.txt")), format!("{status}\n"))?;
                break;
            }
            if Instant::now() >= deadline {
                return Err(fail(format!("worker {role} outlived its game")).into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let status_b = game_b.child.wait()?;
    if !status_b.success() {
        return Err(fail(format!("game b's launcher exited {status_b}")).into());
    }
    drop((worker_a, worker_b, game_b));
    cleared(&names, out)?;
    println!("LUDUS_GATE all four jails are gone (including {a_name})");
    println!("LUDUS_GATE_OK");
    Ok(())
}
