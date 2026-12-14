//! Trusted supervisor for the two-app acceptance gate in a disposable FreeBSD guest.
//! The two fixture apps never receive the supervisor's evidence directory.

#![deny(clippy::undocumented_unsafe_blocks)]
#[path = "host/activation_roles.rs"]
mod activation_roles;
#[path = "gate/client.rs"]
mod client;
#[path = "host/native_public.rs"]
mod native_public;
#[path = "host/viewport.rs"]
mod viewport;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const WORKER: &str = "org.atrium.fresco.path-worker";
const APP_A: &str = "org.atrium.fresco.path-a";
const APP_B: &str = "org.atrium.fresco.path-b";
const RENDER_UID: u32 = 65011;
const CAP_MB: u64 = 128;
// Active and staged versions have independently bounded logical sizes.
const SCENE_BYTES: u64 = 1024;
const PHYSICAL_STORAGE: u64 = 200_000;
const OWNER_BYTES: u64 = 2 * SCENE_BYTES;
const CALL_TIMEOUT: Duration = Duration::from_secs(45);

fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

fn query(bin: &str, args: &[&str]) -> Result<String> {
    let q = Command::new("/usr/bin/timeout")
        .args(["-k", "1", "8", bin])
        .args(args)
        .output()?;
    if !q.status.success() {
        return Err(fail(format!(
            "{bin} {args:?}: {} {}",
            q.status,
            String::from_utf8_lossy(&q.stderr)
        ))
        .into());
    }
    Ok(String::from_utf8(q.stdout)?)
}

fn control_line(stream: &mut UnixStream) -> Result<String> {
    control_line_with_timeout(stream, CALL_TIMEOUT)
}
fn control_line_with_timeout(stream: &mut UnixStream, timeout: Duration) -> Result<String> {
    // A stream timeout on individual bytes alone would allow dribbling forever.
    let deadline = Instant::now() + timeout;
    let mut line = Vec::new();
    while line.len() < 128 {
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or("control deadline")?;
        stream.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let mut b = [0u8];
        stream.read_exact(&mut b)?;
        if b == [b'\n'] {
            return Ok(String::from_utf8(line)?);
        }
        if !b[0].is_ascii_graphic() && b != [b' '] {
            return Err("invalid gate control record".into());
        }
        line.push(b[0]);
    }
    Err("overlong gate control record".into())
}
fn expect(stream: &mut UnixStream, wanted: &str) -> Result<()> {
    let got = control_line(stream)?;
    if got != wanted {
        return Err(fail(format!("expected {wanted:?}, got {got:?}")).into());
    }
    Ok(())
}

struct Job {
    child: Child,
    control: UnixStream,
    name: String,
    program: String,
    uid: u32,
}
impl Drop for Job {
    fn drop(&mut self) {
        // Killing the local portcullis exec client closes its launch socket.
        // Portcullisd reaps the jail; the supervisor checks disappearance separately.
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn launch(
    bundle: &str,
    program: &str,
    caller: &str,
    uid: u32,
    tag: &str,
    wire: UnixStream,
    logs: &Path,
) -> Result<Job> {
    let group = query("/usr/bin/id", &["-gn", caller])?;
    let group = group.trim();
    let (control, child_control) = UnixStream::pair()?;
    control.set_write_timeout(Some(CALL_TIMEOUT))?;
    let child = Command::new("/usr/sbin/chroot")
        .args([
            "-u",
            caller,
            "-g",
            group,
            "-G",
            group,
            "/",
            "/usr/local/bin/portcullis",
            "exec",
            "--daemon",
            "--instance",
            tag,
            "--require-memory-limit",
            bundle,
        ])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("USER", caller)
        .env("LOGNAME", caller)
        .stdin(Stdio::from(OwnedFd::from(wire)))
        .stdout(Stdio::from(OwnedFd::from(child_control)))
        .stderr(Stdio::from(File::create(logs.join(format!("{tag}.log")))?))
        .spawn()?;
    Ok(Job {
        child,
        control,
        name: format!("app-{}--{tag}", bundle.replace('.', "-")),
        program: program.into(),
        uid,
    })
}

fn jid(job: &Job) -> Option<u32> {
    query("/usr/sbin/jls", &["-j", &job.name, "jid", "name", "path"])
        .ok()
        .and_then(|out| {
            let parts: Vec<_> = out.split_whitespace().collect();
            if parts.len() != 3
                || parts[1] != job.name
                || parts[2] != format!("/var/lib/atrium/jails/{}", job.name)
            {
                return None;
            }
            parts[0].parse().ok().filter(|v| *v != 0)
        })
}

fn attest(jobs: &[Job], output: &Path) -> Result<Vec<u32>> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    while Instant::now() < deadline {
        let Some(jids) = jobs.iter().map(jid).collect::<Option<Vec<_>>>() else {
            std::thread::sleep(Duration::from_millis(150));
            continue;
        };
        let ps = query("/bin/ps", &["-axo", "jid,uid,ruid,ucomm"])?;
        if jids.iter().collect::<HashSet<_>>().len() != jobs.len() {
            return Err("shared JID".into());
        }
        let mut rctl = String::new();
        let mut found = true;
        for (job, id) in jobs.iter().zip(&jids) {
            let rows = ps.lines().filter_map(|l| {
                let mut f = l.split_whitespace();
                Some((
                    f.next()?.parse::<u32>().ok()?,
                    f.next()?.parse::<u32>().ok()?,
                    f.next()?.parse::<u32>().ok()?,
                    f.next()?,
                ))
            });
            if !rows
                .into_iter()
                .any(|row| row == (*id, job.uid, job.uid, job.program.as_str()))
            {
                found = false;
                break;
            }
            let subject = format!("jail:{}", job.name);
            let rules = query("/usr/bin/rctl", &[&subject])?;
            let rss = format!("{subject}:memoryuse:sigkill={}", CAP_MB << 20);
            if !rules
                .lines()
                .any(|line| line.split('/').next() == Some(rss.as_str()))
            {
                return Err(fail(format!("{} missing expected RSS cap: {rules}", job.name)).into());
            }
            rctl += &format!(
                "{subject} jid={id} euid={}\n{rules}{}\n",
                job.uid,
                query("/usr/bin/rctl", &["-u", &subject])?
            );
        }
        if found {
            fs::write(
                output.join("jails.txt"),
                query("/usr/sbin/jls", &["jid", "name", "path"])?,
            )?;
            fs::write(output.join("processes.txt"), ps)?;
            fs::write(output.join("jail-resources.txt"), rctl)?;
            return Ok(jids);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err("timed out identifying live jailed entrypoints; see individual logs".into())
}

// The physical channel receives an application-byte floor from this fixed
// test pool. It covers no process RSS or device-residency promise.
struct Pool {
    capacity: u64,
    owners: HashMap<u32, u64>,
}
impl Pool {
    fn used(&self) -> u64 {
        self.owners.values().sum()
    }
    fn admit(&mut self, owner: u32, bytes: u64) -> bool {
        if bytes == 0 || self.owners.contains_key(&owner) || bytes > self.capacity - self.used() {
            return false;
        }
        self.owners.insert(owner, bytes);
        true
    }
}

fn bootstrap(
    worker: &mut Job,
    owner: Option<u32>,
    pin: Option<opifex::renderer::Pinned>,
    displayed: bool,
) -> Result<(String, u32, Option<String>)> {
    // Opifex installs signed directories without write permission for other
    // users. Set the conventional scratch mode on this *live upper layer*.
    // The worker is paused on its private control fd until START.
    let tmp = format!("/var/lib/atrium/jails/{}/tmp", worker.name);
    let meta = fs::symlink_metadata(&tmp)?;
    if !meta.is_dir() || meta.uid() != 0 {
        return Err("worker scratch must be a root-owned directory".into());
    }
    // The jail mountpoint is attested above. FreeBSD chmod -h never follows
    // a symlink at its final component; all ancestors belong to the host.
    query("/bin/chmod", &["-h", "1777", &tmp])?;
    let mut bytes = [0u8; 20];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let token: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    let generation = u32::from_ne_bytes(bytes[16..].try_into()?).max(1);
    let op = if displayed { "START_DISPLAY" } else { "START" };
    if let Some(pin) = pin {
        let digest = opifex::content::hex(&pin.digest);
        writeln!(
            worker.control,
            "{op} {token} {generation} {SCENE_BYTES} {digest} {PHYSICAL_STORAGE} {}",
            pin.namespace
        )?;
        expect(&mut worker.control, "SEND_BUNDLE")?;
        atrium_fdpass::send_fd(worker.control.as_raw_fd(), pin.file.as_raw_fd())?;
    } else {
        writeln!(worker.control, "{op} {token} {generation} {SCENE_BYTES}")?;
    }
    let child = if displayed {
        expect(&mut worker.control, "SEND_FRESCO")?;
        viewport::pass_display(&mut worker.control)?;
        let line = control_line(&mut worker.control)?;
        Some(
            line.strip_prefix("READY ")
                .ok_or("missing child token")?
                .to_string(),
        )
    } else {
        expect(&mut worker.control, "READY")?;
        None
    };
    eprintln!(
        "owner_jid={owner:?} worker={} generation={generation} admitted={SCENE_BYTES}",
        worker.name
    );
    Ok((token, generation, child))
}

fn export(worker: &Job, dir: &Path, displayed: bool) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    let files = [
        ("frame-1.rgba32f-le", 76800, true),
        ("frame-2.rgba32f-le", 76800, true),
        ("frame-3.rgba32f-le", 76800, true),
        ("graph-1.aq", 65536 + 8192, false),
        ("graph-2.aq", 65536 + 8192, false),
        ("graph-3.aq", 65536 + 8192, false),
        ("scene-1.postcard", 65536, false),
        ("scene-2.postcard", 65536, false),
        ("scene-3.postcard", 65536, false),
        ("requests.aq", 1 << 20, false),
        ("replies.aq", 1 << 20, false),
        ("receiver.tsv", 1 << 17, false),
    ];
    for (name, max, exact) in
        files
            .into_iter()
            .chain(displayed.then_some(("viewport.tsv", 1 << 17, false)))
    {
        let data = read_evidence(worker, name, max, exact)?;
        fs::write(dir.join(name), data)?;
    }
    Ok(())
}

fn read_evidence(worker: &Job, name: &str, max: u64, exact: bool) -> Result<Vec<u8>> {
    // Resolve the worker-supplied path under its jail as the worker user.
    // The host writes only fixed filenames under its own private directory.
    let mut read = Command::new("/usr/bin/timeout")
        .args([
            "-k",
            "1",
            "8",
            "/usr/sbin/jexec",
            "-u",
            "_fresco-render",
            &worker.name,
            "/bin/cat",
            &format!("/tmp/fresco3d-evidence/{name}"),
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut data = Vec::new();
    let result = read
        .stdout
        .take()
        .ok_or("missing export pipe")?
        .take(max + 1)
        .read_to_end(&mut data);
    if result.is_err() || data.len() as u64 > max {
        let _ = read.kill();
    }
    let status = read.wait()?;
    result?;
    if !status.success()
        || data.is_empty()
        || data.len() as u64 > max
        || (exact && data.len() as u64 != max)
    {
        return Err(fail(format!(
            "invalid {} export {name}: {} bytes {status}",
            worker.name,
            data.len()
        ))
        .into());
    }
    Ok(data)
}

fn display_checkpoint(jobs: &[Job], out: &Path, label: &str, versions: [u64; 2]) -> Result<()> {
    for ((job, role), version) in jobs[2..].iter().zip(["a", "b"]).zip(versions) {
        let data = read_evidence(job, "viewport.tsv", 1 << 17, false)?;
        let fields = std::str::from_utf8(&data)?
            .lines()
            .skip(1)
            .map(|line| {
                line.split('\t')
                    .next()
                    .ok_or("missing version")?
                    .parse::<u64>()
                    .map_err(|_| "invalid version")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if fields != (1..=version).collect::<Vec<_>>() {
            return Err(fail(format!(
                "unexpected {label} worker {role} viewport versions {fields:?}"
            ))
            .into());
        }
        fs::write(out.join(format!("viewport-{label}-{role}.tsv")), data)?;
    }
    Ok(())
}

fn cleared(names: &[String], out: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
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

fn worker_policy(text: &str) -> Result<&'static str> {
    let policy: toml::Table = toml::from_str(text)?;
    let Some(workers) = policy.get("workers") else {
        return Ok("absent");
    };
    let workers = workers.as_table().ok_or("invalid workers table")?;
    let Some(entry) = workers.get(WORKER) else {
        return Ok("absent");
    };
    let rule = entry.as_table().ok_or("invalid worker rule")?;
    let callers = rule.get("callers").and_then(toml::Value::as_array);
    if rule.len() != 3
        || !callers.is_some_and(|v| v.len() == 1 && v[0].as_str() == Some("_frescod"))
        || rule.get("run_as").and_then(toml::Value::as_str) != Some("_fresco-render")
        || rule.get("concurrent").and_then(toml::Value::as_integer) != Some(2)
    {
        return Err("existing 3D worker authorization differs from the required rule".into());
    }
    Ok("exact")
}

fn wait_for_exit(jobs: &mut [Job]) -> Result<()> {
    let end = Instant::now() + CALL_TIMEOUT;
    for job in jobs {
        loop {
            if let Some(status) = job.child.try_wait()? {
                if !status.success() {
                    return Err(fail(format!("{} exited {status}", job.name)).into());
                }
                break;
            }
            if Instant::now() >= end {
                return Err("gate process failed to exit".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

fn run_jobs(
    jobs: &mut [Job],
    out: &Path,
    pool: &mut Pool,
    teardown: Option<&mut viewport::Teardown>,
) -> Result<()> {
    let displayed = teardown.is_some();
    let ids = attest(jobs, out)?;
    if displayed {
        viewport::attest_parent_mounts(out, [&jobs[0].name, &jobs[1].name])?;
    }
    if !pool.admit(ids[0], OWNER_BYTES)
        || !pool.admit(ids[1], OWNER_BYTES)
        || pool.admit(ids[0], OWNER_BYTES)
        || pool.admit(0, 1)
    {
        return Err("grant admission failed".into());
    }
    let app_ids = if displayed {
        [viewport::APP_A, viewport::APP_B]
    } else {
        [APP_A, APP_B]
    };
    let mut storage = Pool {
        capacity: 2 * PHYSICAL_STORAGE,
        owners: HashMap::new(),
    };
    let mut launch_worker = |i: usize| -> Result<_> {
        let jail = Path::new("/var/lib/atrium/jails").join(&jobs[i].name);
        let pin = opifex::renderer::for_mounted_title(app_ids[i], &jail)?;
        if pin.is_some() && !storage.admit(ids[i], PHYSICAL_STORAGE) {
            return Err("physical storage grant denied".into());
        }
        bootstrap(&mut jobs[2 + i], Some(ids[i]), pin, displayed)
    };
    let a = launch_worker(0)?;
    let b = launch_worker(1)?;
    if a.0 == b.0 {
        return Err("duplicate owner token".into());
    }
    let mut parents = Vec::new();
    for (job, grant) in jobs[..2].iter_mut().zip([&a, &b]) {
        let prefix = format!("READY {} {}", grant.0, grant.1);
        if displayed {
            let line = control_line(&mut job.control)?;
            let parent = line
                .strip_prefix(&(prefix + " "))
                .ok_or("app grant mismatch at viewport readiness")?;
            parents.push(parent.to_string());
        } else {
            expect(&mut job.control, &prefix)?;
        }
    }
    if let Some(teardown) = teardown {
        viewport::attach(
            out,
            teardown,
            parents.try_into().map_err(|_| "missing parent")?,
            [
                a.2.ok_or("missing child A token")?,
                b.2.ok_or("missing child B token")?,
            ],
            jobs[0].uid,
            &ids,
            [a.1, b.1],
        )?;
        display_checkpoint(jobs, out, "before", [1, 1])?;
        fs::write(out.join("geometry-ready.tsv"), viewport::geometry()?)?;
        viewport::barrier(out, "viewport-ready", "before-captured")?;
    }
    writeln!(jobs[0].control, "STEP {} {}", b.0, b.1)?;
    if displayed {
        fs::write(
            out.join("input-ready"),
            "click A via connected Fenestra viewer\n",
        )?;
        if control_line_with_timeout(&mut jobs[0].control, Duration::from_secs(150))?
            != "CAMERA_MOVED"
        {
            return Err("displayed A did not acknowledge the new camera".into());
        }
        display_checkpoint(jobs, out, "after", [2, 1])?;
        fs::write(out.join("geometry-after.tsv"), viewport::geometry()?)?;
        viewport::barrier(out, "viewport-updated", "after-captured")?;
        writeln!(jobs[0].control, "RESUME")?;
    }
    expect(&mut jobs[0].control, "DONE")?;
    writeln!(jobs[1].control, "STEP")?;
    expect(&mut jobs[1].control, "DONE")?;
    export(&jobs[2], &out.join("worker-a"), displayed)?;
    export(&jobs[3], &out.join("worker-b"), displayed)?;
    for job in &mut jobs[..2] {
        writeln!(job.control, "QUIT")?;
    }
    wait_for_exit(jobs)?;
    fs::write(
        out.join("physical-storage.txt"),
        format!(
            "capacity={} reserved={} owners={}\n",
            storage.capacity,
            storage.used(),
            storage.owners.len()
        ),
    )?;
    fs::write(out.join("grants.txt"), format!("heap=retained-scene-application-bytes\ncapacity={}\n{} owner_jid={} worker_jid={} generation={} grant={}\n{} owner_jid={} worker_jid={} generation={} grant={}\nduplicate_refused=1\nover_capacity_refused=1\n",pool.capacity,app_ids[0],ids[0],ids[2],a.1,OWNER_BYTES,app_ids[1],ids[1],ids[3],b.1,OWNER_BYTES))?;
    Ok(())
}

fn main() -> Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--native-public")) {
        let args = std::env::args_os()
            .skip(2)
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        return match args.as_slice() {
            [package, out] => native_public::run(package, out, false),
            [package, out, flag] if flag.as_os_str() == "--observe" => native_public::run(package, out, true),
            _ => Err("usage: fresco-3d-gate-host --native-public PUBLIC_F3X NEW_EVIDENCE_DIR [--observe]".into()),
        };
    }
    if std::env::args().nth(1).as_deref() == Some("--activation-roles") {
        return activation_roles::run(&std::env::args().skip(2).collect::<Vec<_>>());
    }

    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--viewport-binder")) {
        return viewport::binder();
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--viewport-geometry")) {
        print!("{}", viewport::geometry()?);
        return Ok(());
    }
    let displayed =
        std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--viewport"));

    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--worker-policy")) {
        let path = std::env::args_os().nth(2).ok_or("expected policy file")?;
        println!("{}", worker_policy(&fs::read_to_string(path)?)?);
        return Ok(());
    }
    let out = PathBuf::from(
        std::env::args_os()
            .nth(if displayed { 2 } else { 1 })
            .ok_or("usage: fresco-3d-gate-host [--viewport] NEW_OUTPUT_DIR")?,
    );
    fs::DirBuilder::new().mode(0o700).create(&out)?;
    let app_uid = query("/usr/bin/id", &["-u", "atriumdev"])?
        .trim()
        .parse::<u32>()?;
    if app_uid == 0 || app_uid == RENDER_UID {
        return Err("unexpected application UID".into());
    }
    let mut entropy = [0; 4];
    File::open("/dev/urandom")?.read_exact(&mut entropy)?;
    let nonce = u32::from_ne_bytes(entropy);
    let (wa, aa) = UnixStream::pair()?;
    let (wb, ab) = UnixStream::pair()?;
    let mut teardown = if displayed {
        Some(viewport::Teardown::begin(&out)?)
    } else {
        None
    };
    let mut jobs = Vec::new();
    let mut pool = Pool {
        capacity: 2 * OWNER_BYTES,
        owners: HashMap::new(),
    };
    let result = (|| {
        for (bundle, program, caller, uid, role, wire) in [
            (
                if displayed { viewport::APP_A } else { APP_A },
                if displayed { "window-a" } else { "app-a" },
                "atriumdev",
                app_uid,
                "a",
                aa,
            ),
            (
                if displayed { viewport::APP_B } else { APP_B },
                if displayed { "window-b" } else { "app-b" },
                "atriumdev",
                app_uid,
                "b",
                ab,
            ),
            (
                WORKER,
                "fresco-3d-renderer",
                "_frescod",
                RENDER_UID,
                "ra",
                wa,
            ),
            (
                WORKER,
                "fresco-3d-renderer",
                "_frescod",
                RENDER_UID,
                "rb",
                wb,
            ),
        ] {
            jobs.push(launch(
                bundle,
                program,
                caller,
                uid,
                &format!("p{nonce:08x}{role}"),
                wire,
                &out,
            )?);
        }
        run_jobs(&mut jobs, &out, &mut pool, teardown.as_mut())
    })();
    let names = jobs.iter().map(|j| j.name.clone()).collect::<Vec<_>>();
    drop(jobs);
    let mut issues = Vec::new();
    if let Err(e) = &result {
        issues.push(format!("gate failed: {e}"));
    }
    let mut evidence = String::new();
    match cleared(&names, &out) {
        Ok(()) => {
            pool.owners.clear();
            evidence += &format!(
                "jails_removed={}\nscene_bytes_in_use={}\n",
                names.len(),
                pool.used()
            );
        }
        Err(e) => issues.push(format!("jail cleanup failed: {e}")),
    }
    if let Some(teardown) = teardown {
        match teardown.verify(&out) {
            Ok(()) => evidence += "fixture_surfaces_released=1\n",
            Err(e) => issues.push(format!("viewport cleanup failed: {e}")),
        }
    }
    for issue in &issues {
        evidence.push_str(issue);
        evidence.push('\n');
    }
    if let Err(e) = fs::write(out.join("cleanup.txt"), evidence) {
        issues.push(format!("writing cleanup evidence failed: {e}"));
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(fail(issues.join("; ")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_worker_authority_is_reusable() {
        let head = format!("[workers.'{WORKER}']\n");
        let exact = "callers=['_frescod']\nrun_as='_fresco-render'\nconcurrent=2";
        assert_eq!(worker_policy("[other]").unwrap(), "absent");
        assert_eq!(worker_policy(&(head.clone() + exact)).unwrap(), "exact");
        for wrong in [
            exact.replace("['_frescod']", "['_frescod','other']"),
            exact.replace("_fresco-render", "root"),
            exact.replace("concurrent=2", "concurrent=3"),
            format!("{exact}\nper_instance=true"),
        ] {
            assert!(worker_policy(&(head.clone() + &wrong)).is_err());
        }
        assert!(worker_policy("workers=1").is_err());
        assert!(worker_policy(&(head.repeat(2) + exact)).is_err());
    }
}
