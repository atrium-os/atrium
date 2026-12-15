//! The origins a persona chose to run live every time (navigator-islands.md
//! D8, I6.6): "Always for this site" on the run-live prompt adds the page's
//! origin, and the chip's "Ask before running live" takes it away. A page
//! of a remembered origin, opened in a recorded trail, runs live without a
//! press; an Unrecorded trail never remembers and is never run unasked.
//!
//! The list is a file under navigatord's store directory, on the persona's
//! encrypted volume, so it is per persona and goes with it (Tessera E5).
//! It is read again on every check, so another window of the same persona,
//! served by another navigatord, or the Settings pane (curia.md §15), sees
//! a change at once. Without a store it is kept in memory only.
//!
//! The file is changed in place, never replaced: the pane sees the app's
//! data through a mount of its own, and a rename made through one view of
//! the directory may not reach a name another view has already looked up.
//! A change holds an exclusive lock on the file itself from its read to
//! its write, and a read holds a shared one, so a revoke in one process
//! and a remember in another can't lose either, and no read sees half a
//! write. Only a remember creates the file; nothing removes it.
//!
//! A file that doesn't read as a list of whole lines of origins counts as
//! empty: an unreadable list, or one cut short, never runs anything
//! unasked.

use std::path::PathBuf;

/// A page's origin as navigatord writes one: `scheme://host[:port]`, from
/// a parsed URL, lower-case and in a narrow alphabet; `None` otherwise.
pub fn origin(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?;
    let o = match u.port() {
        Some(p) => format!("{}://{host}:{p}", u.scheme()),
        None => format!("{}://{host}", u.scheme()),
    };
    o.bytes().all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'.' | b':' | b'/' | b'-' | b'[' | b']' | b'_')).then_some(o)
}

/// The most origins remembered; remembering one more forgets the oldest.
pub const REMEMBERED_MAX: usize = 256;
/// The longest origin kept.
pub const ORIGIN_MAX: usize = 300;
/// The longest file read: every line at its longest.
const FILE_MAX: u64 = (REMEMBERED_MAX * (ORIGIN_MAX + 1)) as u64;

/// Zero-allocation byte check for the narrow persisted HTTPS origin format:
/// `https://host[:port]` with non-empty host, `<= ORIGIN_MAX` bytes, no `/`
/// in authority, and only `[a-z0-9.:/-\[\]_]`.
pub fn is_valid_https_origin_bytes(b: &[u8]) -> bool {
    if b.len() > ORIGIN_MAX || !b.starts_with(b"https://") {
        return false;
    }
    let auth = &b[8..];
    !auth.is_empty()
        && !auth.contains(&b'/')
        && auth.iter().all(|c| {
            matches!(
                c,
                b'a'..=b'z' | b'0'..=b'9' | b'.' | b':' | b'-' | b'[' | b']' | b'_'
            )
        })
}

/// Zero-allocation frame check matching `parse`: empty or newline-terminated
/// within `FILE_MAX`.
pub fn is_well_formed_origin_list_bytes(bytes: &[u8]) -> bool {
    bytes.len() as u64 <= FILE_MAX && (bytes.is_empty() || bytes.ends_with(b"\n"))
}

/// Whether `o` is an origin as navigatord writes one: `https://host` or
/// `https://host:port`, nothing else.
fn origin_ok(o: &str) -> bool {
    is_valid_https_origin_bytes(o.as_bytes()) && origin(o).as_deref() == Some(o)
}

/// At most [`FILE_MAX`] and one bytes of `file`, from its start.
fn read_all(file: &std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(FILE_MAX + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The list in `bytes`: whole lines, each an origin, at most
/// [`REMEMBERED_MAX`] of them; anything else is empty.
fn parse(path: &std::path::Path, bytes: &[u8]) -> Vec<String> {
    let list = is_well_formed_origin_list_bytes(bytes)
        .then(|| std::str::from_utf8(bytes).ok()).flatten()
        .map(|t| t.lines().map(str::to_string).collect::<Vec<_>>())
        .filter(|l| l.len() <= REMEMBERED_MAX && l.iter().all(|o| origin_ok(o)));
    list.unwrap_or_else(|| {
        eprintln!("navigator: {} is not a list of origins; no site runs live unasked", path.display());
        Vec::new()
    })
}

pub struct Remembered {
    file: Option<PathBuf>,
    /// Without a file: the list itself.
    memory: Vec<String>,
}

impl Remembered {
    pub fn new(file: Option<PathBuf>) -> Remembered { Remembered { file, memory: Vec::new() } }

    fn load(&self) -> Vec<String> {
        let Some(f) = &self.file else { return self.memory.clone() };
        let read = || -> std::io::Result<Vec<u8>> {
            let file = std::fs::File::open(f)?;
            file.lock_shared()?;
            read_all(&file)
        };
        match read() {
            Ok(b) => parse(f, &b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => { eprintln!("navigator: {}: {e}; no site runs live unasked", f.display()); Vec::new() }
        }
    }

    /// Change the list under the lock: no other change lands between this
    /// read and this write. `create`: make the file if it isn't there (a
    /// change that only takes away has nothing to do then).
    fn change(&mut self, create: bool, f: impl FnOnce(&mut Vec<String>) -> bool) -> Result<(), String> {
        let Some(path) = self.file.clone() else {
            let mut list = self.memory.clone();
            if f(&mut list) { self.memory = list; }
            return Ok(());
        };
        use std::io::{Seek, Write};
        use std::os::unix::fs::OpenOptionsExt;
        let at = |e: std::io::Error| format!("{}: {e}", path.display());
        if create {
            if let Some(dir) = path.parent() { std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?; }
        }
        let mut file = match std::fs::OpenOptions::new().read(true).write(true).create(create).mode(0o600).open(&path) {
            Ok(file) => file,
            Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(at(e)),
        };
        file.lock().map_err(at)?;
        let mut list = parse(&path, &read_all(&file).map_err(at)?);
        if !f(&mut list) { return Ok(()); }
        let mut text = list.join("\n");
        if !text.is_empty() { text.push('\n'); }
        file.set_len(0).map_err(at)?;
        file.rewind().map_err(at)?;
        file.write_all(text.as_bytes()).map_err(at)?;
        file.sync_data().map_err(at)
    }

    /// Every remembered origin, the newest first (the Settings pane's list).
    pub fn list(&self) -> Vec<String> {
        let mut l = self.load();
        l.reverse();
        l
    }

    /// Ask again before running any site live.
    pub fn forget_all(&mut self) -> Result<(), String> {
        self.change(false, |list| { let had = !list.is_empty(); list.clear(); had })
    }

    /// Whether the page at `url` is of an origin the person chose to run
    /// live every time.
    pub fn holds(&self, url: &str) -> bool {
        origin(url).is_some_and(|o| self.load().contains(&o))
    }

    /// Remember the origin of the page at `url`: last, so it is the newest.
    pub fn remember(&mut self, url: &str) -> Result<(), String> {
        let o = origin(url).filter(|o| origin_ok(o)).ok_or("not an HTTPS origin")?;
        self.change(true, |list| {
            list.retain(|x| *x != o);
            list.push(o);
            if list.len() > REMEMBERED_MAX { list.drain(..list.len() - REMEMBERED_MAX); }
            true
        })
    }

    /// Ask again before running the page at `url`'s origin live.
    pub fn forget(&mut self, url: &str) -> Result<(), String> {
        let Some(o) = origin(url) else { return Ok(()) };
        self.change(false, |list| {
            let before = list.len();
            list.retain(|x| *x != o);
            list.len() != before
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("navigatord-live-remembered-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
    }
    impl Drop for Dir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    #[test]
    fn an_origin_is_remembered_across_navigatords_until_forgotten() {
        let d = Dir::new("keep");
        let file = d.0.join("live-origins");
        let mut a = Remembered::new(Some(file.clone()));
        assert!(!a.holds("https://app.example/app.html"));
        a.remember("https://app.example/app.html?x=1").unwrap();
        let b = Remembered::new(Some(file.clone()));
        assert!(b.holds("https://app.example/other.html"), "another window of the persona sees it");
        assert!(!b.holds("https://api.app.example/"), "an origin, not a site");
        assert!(!b.holds("https://app.example:8443/"), "the port is part of it");
        assert!(!b.holds("http://app.example/"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "https://app.example\n");
        a.remember("https://b.example/").unwrap();
        assert_eq!(b.list(), vec!["https://b.example".to_string(), "https://app.example".to_string()], "newest first");
        a.forget("https://app.example/").unwrap();
        assert!(!b.holds("https://app.example/app.html"));
        assert!(a.remember("http://app.example/").is_err());
        assert!(a.remember("not a url").is_err());
        a.forget_all().unwrap();
        assert!(b.list().is_empty());
    }

    #[test]
    fn changes_from_two_navigatords_at_once_are_none_of_them_lost() {
        let d = Dir::new("race");
        let file = d.0.join("live-origins");
        let threads: Vec<_> = (0..8).map(|t| {
            let file = file.clone();
            std::thread::spawn(move || {
                let mut m = Remembered::new(Some(file));
                for i in 0..10 { m.remember(&format!("https://t{t}-{i}.example/")).unwrap(); }
                for i in 0..10 { if i % 2 == 0 { m.forget(&format!("https://t{t}-{i}.example/")).unwrap(); } }
            })
        }).collect();
        for t in threads { t.join().unwrap(); }
        let m = Remembered::new(Some(file));
        for t in 0..8 {
            for i in 0..10 {
                assert_eq!(m.holds(&format!("https://t{t}-{i}.example/")), i % 2 == 1, "t{t}-{i}");
            }
        }
    }

    #[test]
    fn a_change_keeps_the_file_and_a_forget_makes_none() {
        use std::os::unix::fs::MetadataExt;
        let d = Dir::new("inode");
        let file = d.0.join("live-origins");
        let mut m = Remembered::new(Some(file.clone()));
        m.forget("https://app.example/").unwrap();
        m.forget_all().unwrap();
        assert!(!file.exists(), "taking away from nothing makes nothing");
        m.remember("https://app.example/").unwrap();
        let ino = std::fs::metadata(&file).unwrap().ino();
        m.remember("https://b.example/").unwrap();
        m.forget("https://app.example/").unwrap();
        m.forget_all().unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), ino, "changed in place, never replaced");
        assert_eq!(std::fs::read_dir(&d.0).unwrap().count(), 1, "no lock or temporary file beside it");
    }

    #[test]
    fn the_list_is_bounded_and_the_oldest_goes() {
        let mut m = Remembered::new(None);
        for i in 0..REMEMBERED_MAX + 1 { m.remember(&format!("https://s{i}.example/")).unwrap(); }
        assert!(!m.holds("https://s0.example/"));
        assert!(m.holds("https://s1.example/") && m.holds(&format!("https://s{REMEMBERED_MAX}.example/")));
        m.remember("https://s1.example/").unwrap();
        m.remember("https://new.example/").unwrap();
        assert!(m.holds("https://s1.example/"), "remembering again makes it the newest");
        assert!(!m.holds("https://s2.example/"));
    }

    #[test]
    fn a_list_that_does_not_read_runs_nothing_unasked() {
        let d = Dir::new("bad");
        let file = d.0.join("live-origins");
        let m = Remembered::new(Some(file.clone()));
        for bad in [&b"https://app.example\nhttps://app.example/path\n"[..], b"https://app.example\njavascript:x\n",
                    b"\xff\xfe", b"https://app.example\nhttp://app.example\n"] {
            std::fs::write(&file, bad).unwrap();
            assert!(!m.holds("https://app.example/"), "{bad:?}");
        }
        std::fs::write(&file, "https://app.example\n".repeat(REMEMBERED_MAX + 1)).unwrap();
        assert!(!m.holds("https://app.example/"), "too many lines");
        std::fs::write(&file, vec![b'a'; FILE_MAX as usize + 1]).unwrap();
        assert!(!m.holds("https://app.example/"), "too long");
        std::fs::write(&file, "https://app.example").unwrap();
        assert!(!m.holds("https://app.example/"), "a last line cut short: it may be a shorter origin than the one chosen");
        std::fs::write(&file, "https://app.example\n").unwrap();
        assert!(m.holds("https://app.example/"), "the control");
    }

    #[test]
    fn pure_origin_and_parse_validators_enforce_isolation() {
        assert!(is_valid_https_origin_bytes(b"https://app.example:8443"));
        assert!(!is_valid_https_origin_bytes(b"http://app.example"));
        assert!(!is_valid_https_origin_bytes(b"https://app.example/path"));
        assert!(!is_valid_https_origin_bytes(b"https://"));
        assert!(is_well_formed_origin_list_bytes(b""));
        assert!(is_well_formed_origin_list_bytes(b"https://a.example\n"));
        assert!(!is_well_formed_origin_list_bytes(b"https://a.example"));
        assert!(parse(std::path::Path::new("mem"), b"https://a.example\n").len() == 1);
        assert!(parse(std::path::Path::new("mem"), b"https://a.example").is_empty());
        assert!(parse(std::path::Path::new("mem"), b"https://a.example/p\n").is_empty());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_https_origin_bytes_isolation() {
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let buf: [u8; 16] = kani::any();
        if is_valid_https_origin_bytes(&buf[..len]) {
            assert!(len > 8 && len <= ORIGIN_MAX);
            assert!(buf[..len].starts_with(b"https://"));
            assert!(!buf[8..len].contains(&b'/'));
        }
    }

    #[kani::proof]
    fn prove_origin_list_frame_bounds() {
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let buf: [u8; 16] = kani::any();
        if is_well_formed_origin_list_bytes(&buf[..len]) {
            assert!((len as u64) <= FILE_MAX);
            assert!(len == 0 || buf[len - 1] == b'\n');
        }
    }
}
