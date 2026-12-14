//! Mount mechanics shared by every jail lane.
//!
//! ★★ THERE WERE THREE COPIES, AT THREE DIFFERENT QUALITIES — which is worse
//! than three identical ones, because the weakest was on the path nobody was
//! looking at:
//!
//!   - `portcullisd`'s application launch had the good one: re-enumerate each
//!     pass, stop when a pass makes no progress, and WARN loudly about
//!     survivors. It got that way by being debugged, after capability mounts
//!     under the jail path held the overlay busy and every relaunch stacked a
//!     fresh set on top of the survivors — 12 mounts with no jail, no
//!     process, no open file.
//!   - The one-shot lane had a near-copy: convergent, but it spun all sixteen
//!     passes instead of noticing it had stopped making progress, and it knew
//!     about a second root the other did not.
//!   - The CLI's local fallback still had the ORIGINAL: unmount `dev`, then
//!     the jail path twice and hope. That is precisely the version the first
//!     one was fixed away from, left behind on a path that is only reached
//!     when the daemon is down — i.e. when nobody is watching.
//!
//! This is their UNION, not their intersection. Every behaviour any of them
//! had is here, and the differences that were real — force-unmounting,
//! multiple roots — became parameters rather than being averaged away.
//!
//! ★ A STACKED PILE CANNOT BE CLEANED UP AFTERWARDS BY PATH: a path resolves
//! through the topmost layer, so buried mounts answer "not a file system root
//! directory" and are reachable only by fsid. The fix has to be never to
//! leave the pile, which is why teardown converges and why it complains when
//! it cannot.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::{Path, PathBuf};
use std::process::Command;

pub mod sys;

pub use portcullis_jail::JailConfig;

/// Whether to force-unmount.
///
/// ★ A REAL DIFFERENCE BETWEEN THE LANES, kept as a choice rather than
/// averaged. A one-shot worker's jail is already gone by teardown time and
/// nothing should hold its mounts, so forcing costs nothing and guarantees
/// the next run does not stack. An application's mounts may be genuinely
/// busy, and forcing there can take a filesystem away from something still
/// using it — so that path asks politely and reports what survived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Force { No, Yes }

/// Parse `mount -p` output for the mount points at or under any of `roots`,
/// deepest first.
///
/// ★ Pure, and separated from running `mount(8)` precisely so it can be
/// tested on a host with none of these filesystems — the subtle part is the
/// prefix rule, not the subprocess.
pub fn parse_mounts(output: &str, roots: &[&Path]) -> Vec<PathBuf> {
    filter_under(output
        .lines()
        // fstab-style: field 2 is the mount point.
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(PathBuf::from)
        .collect(), roots)
}

/// The mount points at or under any of `roots`, deepest first.
fn filter_under(points: Vec<PathBuf>, roots: &[&Path]) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = points.into_iter()
        // ★ `Path::starts_with` is COMPONENT-wise, so `/a/bc` is not under
        // `/a/b`. A string prefix test would have unmounted a sibling whose
        // name merely began with the root's.
        .filter(|p| roots.iter().any(|r| p == *r || p.starts_with(r)))
        .collect();
    // Deepest first: nested mounts ahead of the parents containing them.
    //
    // ★★ NOT deduplicated. A one-shot jail root is TWO mounts at ONE path —
    // the read-only tree and the union over it — and each entry is one layer
    // to pop (`umount <path>` always takes the topmost). Deduplicating made
    // `converge` count paths instead of layers, so a pass that DID remove the
    // union looked like no progress (2 paths before, 2 after) and it gave up
    // with the tree and the tmpfs still mounted. Measured 2026-09-22: every
    // early exit after the mounts leaked both; the normal exit path happened
    // to avoid it, so nothing had ever exercised it until the devfs refusal.
    v.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    v
}

/// Every mount point at or under any of `roots`, deepest first.
pub fn under(roots: &[&Path]) -> Vec<PathBuf> {
    if let Some(points) = sys::mount_points() {
        return filter_under(points, roots);
    }
    let out = match Command::new("mount").arg("-p").output() {
        Ok(o) => o.stdout,
        // ★ Unreadable reads as EMPTY, and the caller's convergence loop then
        // exits reporting nothing survived — which is why `converge` returns
        // survivors for the caller to check rather than deciding success here.
        Err(_) => return Vec::new(),
    };
    parse_mounts(&String::from_utf8_lossy(&out), roots)
}

/// Unmount everything under `roots` until nothing is left or no progress is
/// made. Returns whatever survived.
///
/// Re-enumerating each pass is what makes it converge: unmounting a layer can
/// reveal another mounted at the same path underneath it. Stopping on no
/// progress is what keeps it from spinning against something genuinely held.
pub fn converge(roots: &[&Path], force: Force) -> Vec<PathBuf> {
    for _ in 0..16 {
        let ms = under(roots);
        if ms.is_empty() { return Vec::new() }
        let before = ms.len();
        for m in &ms {
            match sys::unmount(m, force == Force::Yes) {
                Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
                _ => continue,
            }
            let mut c = Command::new("umount");
            if force == Force::Yes { c.arg("-f"); }
            let _ = c.arg(m).stderr(std::process::Stdio::null()).status();
        }
        if under(roots).len() == before { break }
    }
    under(roots)
}

/// Wait (bounded) until no jail named `name` exists, dying ones included.
///
/// ★★ A DYING JAIL PINS ITS ROOT. It holds a reference to the root vnode until
/// it is finally freed, so its mounts cannot be unmounted — and a teardown that
/// tried anyway left the pile STACKED: measured, a relaunch inside the window
/// left 4 mounts on one app root. A networked jail dies slowly (TCP TIME_WAIT
/// in its own stack held one for 2×MSL = 60 s), so every teardown waits here
/// between `jail -r` and unmounting. Returns false at the deadline; the caller
/// then reports survivors rather than guessing.
pub fn wait_jail_gone(name: &str, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if let Ok(id) = sys::jail_id(name, true) {
            if id.is_none() { return true }
            if start.elapsed() >= timeout {
                eprintln!("portcullis: jail {name} is still dying after {}s — its mounts \
                           stay pinned until it is freed", timeout.as_secs());
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        let exists = Command::new("jls").args(["-d", "-j", name, "jid"])
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .status().map(|s| s.success()).unwrap_or(false);
        if !exists { return true }
        if start.elapsed() >= timeout {
            eprintln!("portcullis: jail {name} is still dying after {}s — its mounts \
                       stay pinned until it is freed", timeout.as_secs());
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// How long a teardown waits for a dying jail. App stacks run with a 1 s MSL
/// (TIME_WAIT 2 s — network.md §0), so this is several times the expected
/// worst case, not a guess at it.
pub const JAIL_GONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Report survivors. ★ Gate on the mounts being GONE, not on having called
/// umount: a silent leak is invisible until the stack is unrecoverable.
pub fn warn_survivors(who: &str, survivors: &[PathBuf]) {
    if survivors.is_empty() { return }
    eprintln!("{who}: WARNING {} mount(s) survived teardown \
               — a relaunch will stack on top of them:", survivors.len());
    for m in survivors.iter().take(6) {
        eprintln!("{who}:   {}", m.display());
    }
}

/// Refuse a jail whose devfs would hide nothing. Call immediately before every
/// `jail -c`.
///
/// Create the destinations a jail's mounts need. ★ `jail(8)` does not create
/// mountpoints; without this a capability mount fails with "No such file or
/// directory" after everything else has succeeded.
///
/// Directory-or-file is decided by stat'ing the SOURCE: a nullfs mount of a
/// file onto a directory fails, and so does the reverse.
pub fn ensure_mountpoints(jc: &JailConfig) -> Result<(), String> {
    for (src, dst) in &jc.copies {
        place_copy(src, dst)?;
    }
    for m in &jc.mounts {
        // ★ A source that isn't there (a service whose socket folder is
        // missing, say) says nothing about the mountpoint's kind. Guessing
        // "file" left a 0-byte file where a folder belongs, and every later
        // launch failed on it with "File exists" once the service was back.
        // Nothing is made; the mount itself reports the missing source.
        let Ok(src) = std::fs::metadata(&m.src) else { continue };
        if let Some(parent) = m.dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir mountpoint parent {}: {e}", parent.display()))?;
        }
        replace_wrong_kind(&m.dst, src.is_dir())?;
        if src.is_dir() {
            std::fs::create_dir_all(&m.dst)
                .map_err(|e| format!("mkdir mountpoint {}: {e}", m.dst.display()))?;
        } else if std::fs::symlink_metadata(&m.dst).is_err() {
            std::fs::File::create(&m.dst)
                .map_err(|e| format!("touch mountpoint {}: {e}", m.dst.display()))?;
        }
    }
    Ok(())
}

/// Copy host file `src` to `dst` in a jail's writable root. The root may
/// hold what the app left in an earlier run, so nothing there is followed:
/// a symlink on the way is refused, and the file is made new (O_EXCL,
/// O_NOFOLLOW) after removing whatever was at `dst` (unlink never follows).
fn place_copy(src: &Path, dst: &Path) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let bytes = std::fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let parent = dst.parent().ok_or_else(|| format!("{}: no parent", dst.display()))?;
    match std::fs::symlink_metadata(parent) {
        Ok(md) if md.file_type().is_symlink() || !md.is_dir() =>
            return Err(format!("{} is in the way: not a folder", parent.display())),
        Ok(_) => {}
        Err(_) => std::fs::create_dir(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?,
    }
    match std::fs::symlink_metadata(dst) {
        Ok(md) if md.is_dir() => return Err(format!("{} is in the way: a folder", dst.display())),
        Ok(_) => std::fs::remove_file(dst).map_err(|e| format!("replace {}: {e}", dst.display()))?,
        Err(_) => {}
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o444)
        .custom_flags(libc::O_NOFOLLOW).open(dst)
        .map_err(|e| format!("create {}: {e}", dst.display()))?;
    f.write_all(&bytes).map_err(|e| format!("write {}: {e}", dst.display()))
}

/// A mountpoint left behind as the other kind (an empty file where the
/// source is now a folder, or an empty folder where it is a file or socket)
/// is a placeholder from an earlier launch: it is removed so the right kind
/// can be made. Anything else in the way, a symlink or something with
/// content, is refused rather than touched.
fn replace_wrong_kind(dst: &Path, want_dir: bool) -> Result<(), String> {
    let Ok(md) = std::fs::symlink_metadata(dst) else { return Ok(()) };
    let ft = md.file_type();
    if ft.is_dir() == want_dir && !ft.is_symlink() { return Ok(()) }
    if !want_dir && !ft.is_dir() && !ft.is_symlink() { return Ok(()) }
    let r = if ft.is_file() && md.len() == 0 {
        std::fs::remove_file(dst)
    } else if ft.is_dir() {
        std::fs::remove_dir(dst)
    } else {
        return Err(format!("mountpoint {} is in the way: not a {}", dst.display(), if want_dir { "folder" } else { "file" }));
    };
    r.map_err(|e| format!("mountpoint {} is the wrong kind and can't be replaced: {e}", dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_kind_placeholder_is_replaced_and_content_is_not() {
        let d = std::env::temp_dir().join(format!("atrium-mp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("limen");
        std::fs::write(&f, b"").unwrap();
        replace_wrong_kind(&f, true).unwrap();
        assert!(!f.exists(), "the empty file was left");
        std::fs::create_dir(&f).unwrap();
        replace_wrong_kind(&f, true).unwrap();
        assert!(f.is_dir(), "a folder where a folder belongs was touched");
        replace_wrong_kind(&f, false).unwrap();
        assert!(!f.exists(), "the empty folder was left where a file belongs");
        std::fs::write(&f, b"x").unwrap();
        assert!(replace_wrong_kind(&f, true).is_err(), "a file with content was replaced");
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink("/", &f).unwrap();
        assert!(replace_wrong_kind(&f, true).is_err(), "a symlink was accepted");
        let _ = std::fs::remove_dir_all(&d);
    }

    const SAMPLE: &str = "\
/dev/gpt/atrium-root / ufs rw 1 1
/root/wapp /var/lib/atrium/jails/app ro,nullfs 0 0
tmpfs /var/run/portcullis-exec/app tmpfs rw 0 0
/var/run/portcullis-exec/app /var/lib/atrium/jails/app unionfs rw 0 0
devfs /var/lib/atrium/jails/app/dev devfs rw 0 0
/atrium/sockets/fresco /var/lib/atrium/jails/app/atrium/sockets/fresco nullfs rw 0 0
/root/other /var/lib/atrium/jails/app-sibling ro,nullfs 0 0
";

    fn p(s: &str) -> PathBuf { PathBuf::from(s) }

    #[test]
    fn finds_every_mount_under_the_root() {
        let got = parse_mounts(SAMPLE, &[Path::new("/var/lib/atrium/jails/app")]);
        assert!(got.contains(&p("/var/lib/atrium/jails/app")));
        assert!(got.contains(&p("/var/lib/atrium/jails/app/dev")));
        assert!(got.contains(&p("/var/lib/atrium/jails/app/atrium/sockets/fresco")));
    }

    /// ★★ THE PREFIX TRAP. `app-sibling` starts with the string `app` but is
    /// not under it. A string prefix test would unmount another jail's stack.
    #[test]
    fn a_sibling_whose_name_starts_with_the_root_is_not_under_it() {
        let got = parse_mounts(SAMPLE, &[Path::new("/var/lib/atrium/jails/app")]);
        assert!(!got.contains(&p("/var/lib/atrium/jails/app-sibling")),
            "a sibling was swept into the root's teardown: {got:?}");
    }

    /// Deepest first, or a parent unmounts before the nested mount it holds.
    #[test]
    fn nested_mounts_come_before_their_parents() {
        let got = parse_mounts(SAMPLE, &[Path::new("/var/lib/atrium/jails/app")]);
        let deep = got.iter().position(|x| x.ends_with("sockets/fresco")).unwrap();
        let root = got.iter().position(|x| x == &p("/var/lib/atrium/jails/app")).unwrap();
        assert!(deep < root, "parent would unmount first: {got:?}");
    }

    /// ★ The one-shot lane's writable layer lives OUTSIDE the jail root, so a
    /// teardown that swept only the root left one tmpfs per run alive in
    /// /var/run — invisible to anyone looking at the jail, accumulating as
    /// fast as the pool churned.
    #[test]
    fn several_roots_are_swept_together() {
        let got = parse_mounts(SAMPLE, &[
            Path::new("/var/lib/atrium/jails/app"),
            Path::new("/var/run/portcullis-exec/app"),
        ]);
        assert!(got.contains(&p("/var/run/portcullis-exec/app")), "{got:?}");
        assert!(got.contains(&p("/var/lib/atrium/jails/app/dev")), "{got:?}");
    }

    #[test]
    fn unrelated_mounts_are_left_alone() {
        let got = parse_mounts(SAMPLE, &[Path::new("/var/lib/atrium/jails/app")]);
        assert!(!got.contains(&p("/")), "the root filesystem was selected: {got:?}");
    }

    #[test]
    fn an_empty_or_garbled_table_selects_nothing() {
        assert!(parse_mounts("", &[Path::new("/x")]).is_empty());
        assert!(parse_mounts("garbage\nalso garbage\n", &[Path::new("/x")]).is_empty());
    }

    /// ★★ Two mounts at one path are two layers, and both must be counted —
    /// otherwise popping the top one reads as "no progress" and teardown stops
    /// with the bottom one (and anything it pins) still mounted.
    #[test]
    fn stacked_mounts_at_one_path_are_each_counted() {
        let t = "\
/var/lib/atrium/apps/w /var/lib/atrium/jails/w nullfs ro 0 0
tmpfs /var/run/portcullis-exec/w tmpfs rw 0 0
/var/run/portcullis-exec/w /var/lib/atrium/jails/w unionfs rw 0 0
";
        let roots = [Path::new("/var/lib/atrium/jails/w"), Path::new("/var/run/portcullis-exec/w")];
        let v = parse_mounts(t, &roots);
        assert_eq!(v.len(), 3, "each layer is one entry: {v:?}");
        assert_eq!(v.iter().filter(|p| p.ends_with("jails/w")).count(), 2, "{v:?}");
    }
}

/// Save the revision visible on the read-only lower mount before an app's
/// writable overlay hides it. Mount ids distinguish successive uses of a path.
pub const REVISION_MARKER: &str = ".opifex-revision";
const LIVE_REVISIONS: &str = "/var/run/atrium/opifex-mounts";

/// Hold this from before reading the manifest until its lower mount has a receipt.
/// Activation takes the exclusive side of the same host-owned lock.
pub fn revision_lock(root: &Path, exclusive: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = root.join("opifex");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .custom_flags(libc::O_NOFOLLOW).mode(0o600).open(dir.join("activation.lock"))?;
    if exclusive { file.lock()?; } else { file.lock_shared()?; }
    Ok(file)
}

pub fn hold_installed(tree: &Path) -> std::io::Result<Option<std::fs::File>> {
    let root = Path::new("/var/lib/atrium");
    if tree.parent() != Some(root.join("apps").as_path()) { return Ok(None); }
    let lock = revision_lock(root, false)?;
    if Path::new("/var/db/atrium/opifex/activating.json").try_exists()? {
        return Err(std::io::Error::other("package activation pending recovery"));
    }
    Ok(Some(lock))
}

fn receipt_path(mount: &sys::Mount) -> PathBuf {
    Path::new(LIVE_REVISIONS).join(format!("{:08x}-{:08x}", mount.id[0], mount.id[1]))
}

/// The caller excludes new lower mounts while collecting the kernel snapshot.
pub fn prune_revision_receipts(mounts: &[sys::Mount]) -> std::io::Result<()> {
    let dir = Path::new(LIVE_REVISIONS);
    if !dir.try_exists()? { return Ok(()); }
    let live: std::collections::BTreeSet<_> = mounts.iter().map(receipt_path).collect();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_file() && !live.contains(&e.path()) { std::fs::remove_file(e.path())?; }
    }
    Ok(())
}

pub fn mounted_revision(mount: &sys::Mount) -> Option<String> {
    std::fs::read_to_string(receipt_path(mount)).ok()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn record_lower_revision(tree: &Path, at: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if tree.parent() != Some(Path::new("/var/lib/atrium/apps")) { return Ok(()); }
    let mount = sys::mounts().and_then(|m| m.into_iter().find(|m| m.at == at && m.kind == Path::new("nullfs") && m.from == tree))
        .ok_or_else(|| Error::other("lower mount missing from kernel mount list"))?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(LIVE_REVISIONS)?;
    let path = receipt_path(&mount);
    match std::fs::remove_file(&path) {
        Ok(()) => (), Err(e) if e.kind() == ErrorKind::NotFound => (), Err(e) => return Err(e),
    }
    let marker = at.join(REVISION_MARKER);
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(marker) {
        Ok(f) if f.metadata()?.is_file() => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        _ => return Err(Error::other("invalid installed revision marker")),
    };
    let mut revision = String::new();
    file.take(65).read_to_string(&mut revision)?;
    if revision.len() != 64 || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::other("invalid installed revision"));
    }
    let mut out = std::fs::OpenOptions::new().write(true).create(true).truncate(true)
        .mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
    out.write_all(revision.as_bytes())
}
