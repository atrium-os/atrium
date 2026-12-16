//! Network share servers (docs/spec/network-shares.md). S1: SFTP; S2:
//! WebDAV over HTTPS (`webdav`, on the small HTTP client in `http`).
//!
//! `SftpFs` serves a remote folder through capsa-fuse's `Backend`: nodes
//! are paths under the share's root, interned to stable ids so the kernel's
//! node ids survive renames (a renamed folder's children are re-keyed with
//! it).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod arca;
pub mod cert;
pub mod dialer;
pub mod http;
pub mod ntlm;
pub mod sftp;
pub mod smb;
pub mod tls;
pub mod webdav;

use std::collections::HashMap;
use std::io::{Read, Write};

use capsa_fat::Error;
use capsa_fuse::{Attr, Backend};

use sftp::{Attrs, Sftp};

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Node {
    id: u64,
    name: String,
    attrs: Attrs,
}

pub struct SftpFs<S: Read + Write> {
    s: Sftp<S>,
    /// id -> remote path; None once removed. Index 0 is unused, 1 is root.
    paths: Vec<Option<String>>,
    ids: HashMap<String, u64>,
    writable: bool,
    /// One open read handle and one open write handle, by node id.
    rd: Option<(u64, Vec<u8>)>,
    wr: Option<(u64, Vec<u8>)>,
    /// The connection failed: operations fail at once until `backoff`
    /// says to try `reconnect` (S4); without it, for good.
    dead: bool,
    reconnect: Option<Reconnect<Sftp<S>>>,
    backoff: dialer::Backoff,
    /// Leave instead: the share then ends for good, and whoever started
    /// the server sees it go (dispensatord reaps it and unmounts).
    exit_on_loss: bool,
}

/// A new session to the same server, with its identity checked again
/// (S4). It may end the process itself when the answer is final (a
/// changed key, a refused login).
pub type Reconnect<C> = Box<dyn FnMut() -> std::result::Result<C, String>>;

fn map(e: sftp::Error) -> Error {
    match e {
        sftp::Error::Status(sftp::status::NO_SUCH_FILE, _) => Error::NotFound,
        sftp::Error::Status(sftp::status::PERMISSION_DENIED, _) => Error::Io("permission denied by the server".into()),
        sftp::Error::Status(c, m) => Error::Io(format!("server status {c}: {m}")),
        other => Error::Io(other.to_string()),
    }
}

impl<S: Read + Write> SftpFs<S> {
    /// `root` is the remote folder the share shows (resolved on the server).
    pub fn new(mut s: Sftp<S>, root: &str, writable: bool) -> std::result::Result<Self, sftp::Error> {
        let root = s.realpath(root)?;
        let a = s.stat(&root)?;
        if !a.is_dir() {
            return Err(sftp::Error::Protocol("the share's root is not a folder"));
        }
        let mut ids = HashMap::new();
        ids.insert(root.clone(), 1);
        Ok(SftpFs { s, paths: vec![None, Some(root)], ids, writable, rd: None, wr: None, dead: false, reconnect: None, backoff: Default::default(), exit_on_loss: false })
    }

    fn path(&self, id: u64) -> Result<&str> {
        self.paths.get(id as usize).and_then(|p| p.as_deref()).ok_or(Error::NotFound)
    }

    fn intern(&mut self, p: String) -> u64 {
        if let Some(&id) = self.ids.get(&p) {
            return id;
        }
        let id = self.paths.len() as u64;
        self.paths.push(Some(p.clone()));
        self.ids.insert(p, id);
        id
    }

    fn child(&self, d: u64, name: &str) -> Result<String> {
        if !sftp::valid_name(name) {
            return Err(Error::InvalidName);
        }
        let dp = self.path(d)?;
        Ok(if dp.ends_with('/') { format!("{dp}{name}") } else { format!("{dp}/{name}") })
    }

    /// A lost connection ends the process (exit status 4) instead of
    /// leaving a share that fails every request.
    pub fn exit_on_loss(mut self) -> Self {
        self.exit_on_loss = true;
        self
    }

    /// Connect again after a loss, through `f`, instead of failing for
    /// good: the mount stays, and its requests fail at once while the
    /// server can't be reached.
    pub fn reconnect_with(mut self, f: Reconnect<Sftp<S>>) -> Self {
        self.reconnect = Some(f);
        self
    }

    fn live(&mut self) -> Result<()> {
        if !self.dead {
            return Ok(());
        }
        if let Some(f) = self.reconnect.as_mut() {
            if self.backoff.ready() {
                match f() {
                    Ok(s) => {
                        eprintln!("atrium-share-sftp: reconnected");
                        self.s = s;
                        // Handles were the old session's.
                        self.rd = None;
                        self.wr = None;
                        self.dead = false;
                        self.backoff.ok();
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("atrium-share-sftp: reconnect: {e}");
                        self.backoff.failed();
                    }
                }
            }
            return Err(Error::Io("the server can't be reached: trying again soon".into()));
        }
        Err(Error::Io("the connection to the server is gone".into()))
    }

    /// Turns a connection-level failure into a dead share.
    fn chk<T>(&mut self, r: std::result::Result<T, sftp::Error>) -> Result<T> {
        if let Err(e @ (sftp::Error::Ssh(_) | sftp::Error::Protocol(_))) = &r {
            if !self.dead && self.reconnect.is_some() {
                // The next request tries at once; then less often.
                eprintln!("atrium-share-sftp: the connection is gone ({e}): reconnecting on the next request");
            }
            self.dead = true;
            if self.exit_on_loss && self.reconnect.is_none() {
                eprintln!("atrium-share-sftp: the connection is gone ({e}): ending the share");
                std::process::exit(4);
            }
        }
        r.map_err(map)
    }

    fn drop_handles_for(&mut self, id: u64) {
        if self.rd.as_ref().is_some_and(|(k, _)| *k == id) {
            if let Some((_, h)) = self.rd.take() {
                let _ = self.s.close(&h);
            }
        }
        if self.wr.as_ref().is_some_and(|(k, _)| *k == id) {
            if let Some((_, h)) = self.wr.take() {
                let _ = self.s.fsync(&h);
                let _ = self.s.close(&h);
            }
        }
    }

    fn forget(&mut self, id: u64) {
        self.drop_handles_for(id);
        if let Some(Some(p)) = self.paths.get(id as usize).cloned() {
            self.ids.remove(&p);
            let prefix = format!("{p}/");
            let under: Vec<(String, u64)> = self.ids.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| (k.clone(), *v)).collect();
            for (k, v) in under {
                self.ids.remove(&k);
                self.paths[v as usize] = None;
            }
            self.paths[id as usize] = None;
        }
    }

    fn node(&mut self, path: String, name: &str, attrs: Attrs) -> Node {
        let id = self.intern(path);
        Node { id, name: name.to_string(), attrs }
    }
}

impl<S: Read + Write> Backend for SftpFs<S> {
    type Dir = u64;
    type Node = Node;
    type Key = u64;

    fn root(&self) -> u64 {
        1
    }
    fn key(n: &Node) -> u64 {
        n.id
    }
    fn name(n: &Node) -> &str {
        &n.name
    }
    fn attr(n: &Node) -> Attr {
        let t = |v: Option<u32>| i64::from(v.unwrap_or(0));
        Attr {
            size: if n.attrs.is_dir() { 0 } else { n.attrs.size.unwrap_or(0) },
            dir: n.attrs.is_dir(),
            read_only: n.attrs.perm.is_some_and(|p| p & 0o200 == 0),
            mtime: t(n.attrs.mtime),
            ctime: t(n.attrs.mtime),
            atime: t(n.attrs.atime),
        }
    }
    fn as_dir(&self, n: &Node) -> Result<u64> {
        if n.attrs.is_dir() {
            Ok(n.id)
        } else {
            Err(Error::NotDir)
        }
    }
    fn list(&mut self, d: u64) -> Result<Vec<Node>> {
        self.live()?;
        let p = self.path(d)?.to_string();
        let r = self.s.list(&p);
        let names = self.chk(r)?;
        let mut out = Vec::with_capacity(names.len());
        for n in names {
            // Only files and folders; links, devices and the rest are not
            // shown (a link's target is the server's business, not ours).
            if !(n.attrs.is_dir() || n.attrs.is_file()) {
                continue;
            }
            let cp = self.child(d, &n.name)?;
            out.push(self.node(cp, &n.name, n.attrs));
        }
        Ok(out)
    }
    fn lookup(&mut self, d: u64, name: &str) -> Result<Node> {
        self.live()?;
        let cp = self.child(d, name)?;
        let r = self.s.stat(&cp);
        let a = self.chk(r)?;
        if !(a.is_dir() || a.is_file()) {
            return Err(Error::NotFound);
        }
        Ok(self.node(cp, name, a))
    }
    fn refresh(&mut self, k: u64) -> Result<Node> {
        self.live()?;
        let p = self.path(k)?.to_string();
        let r = self.s.stat(&p);
        let a = self.chk(r)?;
        let name = p.rsplit('/').next().unwrap_or("").to_string();
        Ok(Node { id: k, name, attrs: a })
    }
    fn read(&mut self, n: &Node, off: u64, buf: &mut [u8]) -> Result<usize> {
        self.live()?;
        if n.attrs.is_dir() {
            return Err(Error::IsDir);
        }
        // Reads see this share's own writes: flush the write handle first.
        if self.wr.as_ref().is_some_and(|(k, _)| *k == n.id) {
            self.drop_handles_for(n.id);
        }
        if self.rd.as_ref().map(|(k, _)| *k) != Some(n.id) {
            if let Some((_, h)) = self.rd.take() {
                let _ = self.s.close(&h);
            }
            let p = self.path(n.id)?.to_string();
            let r = self.s.open(&p, sftp::open::READ);
            let h = self.chk(r)?;
            self.rd = Some((n.id, h));
        }
        let h = self.rd.as_ref().unwrap().1.clone();
        let mut done = 0;
        while done < buf.len() {
            let r = self.s.read(&h, off + done as u64, (buf.len() - done).min(sftp::CHUNK));
            let d = self.chk(r)?;
            if d.is_empty() {
                break;
            }
            buf[done..done + d.len()].copy_from_slice(&d);
            done += d.len();
        }
        Ok(done)
    }
    fn statfs(&mut self) -> Result<(u32, u64, u64)> {
        self.live()?;
        let p = self.path(1)?.to_string();
        let r = self.s.statvfs(&p);
        self.chk(r)
    }
    fn writable(&self) -> bool {
        self.writable
    }
    fn create(&mut self, d: u64, name: &str, dir: bool, _now: i64) -> Result<Node> {
        self.live()?;
        let cp = self.child(d, name)?;
        if dir {
            let r = self.s.mkdir(&cp);
            if let Err(e) = r {
                // SFTP 3 has no "exists" status: tell it apart by looking.
                if self.s.stat(&cp).is_ok() {
                    return Err(Error::Exists);
                }
                return self.chk(Err(e));
            }
        } else {
            let r = self.s.open(&cp, sftp::open::WRITE | sftp::open::CREAT | sftp::open::EXCL);
            match r {
                Ok(h) => {
                    let _ = self.s.close(&h);
                }
                Err(e) => {
                    if self.s.stat(&cp).is_ok() {
                        return Err(Error::Exists);
                    }
                    return self.chk(Err(e));
                }
            }
        }
        let r = self.s.stat(&cp);
        let a = self.chk(r)?;
        Ok(self.node(cp, name, a))
    }
    fn write(&mut self, n: &mut Node, off: u64, data: &[u8], _now: i64) -> Result<usize> {
        self.live()?;
        if self.rd.as_ref().is_some_and(|(k, _)| *k == n.id) {
            if let Some((_, h)) = self.rd.take() {
                let _ = self.s.close(&h);
            }
        }
        if self.wr.as_ref().map(|(k, _)| *k) != Some(n.id) {
            if let Some((k, _)) = self.wr.as_ref() {
                let k = *k;
                self.drop_handles_for(k);
            }
            let p = self.path(n.id)?.to_string();
            let r = self.s.open(&p, sftp::open::WRITE);
            let h = self.chk(r)?;
            self.wr = Some((n.id, h));
        }
        let h = self.wr.as_ref().unwrap().1.clone();
        let r = self.s.write(&h, off, data);
        self.chk(r)?;
        let end = off + data.len() as u64;
        if n.attrs.size.unwrap_or(0) < end {
            n.attrs.size = Some(end);
        }
        Ok(data.len())
    }
    fn truncate(&mut self, n: &mut Node, len: u64, _now: i64) -> Result<()> {
        self.live()?;
        self.drop_handles_for(n.id);
        let p = self.path(n.id)?.to_string();
        let r = self.s.set_size(&p, len);
        self.chk(r)?;
        n.attrs.size = Some(len);
        Ok(())
    }
    fn set_mtime(&mut self, n: &mut Node, t: i64) -> Result<()> {
        self.live()?;
        self.drop_handles_for(n.id);
        let p = self.path(n.id)?.to_string();
        let t = t.clamp(0, i64::from(u32::MAX)) as u32;
        let r = self.s.set_times(&p, n.attrs.atime.unwrap_or(t), t);
        self.chk(r)?;
        n.attrs.mtime = Some(t);
        Ok(())
    }
    fn unlink(&mut self, n: &Node) -> Result<()> {
        self.live()?;
        self.drop_handles_for(n.id);
        let p = self.path(n.id)?.to_string();
        let r = self.s.remove(&p);
        self.chk(r)?;
        self.forget(n.id);
        Ok(())
    }
    fn rmdir(&mut self, n: &Node) -> Result<()> {
        self.live()?;
        let p = self.path(n.id)?.to_string();
        let r = self.s.rmdir(&p);
        if let Err(e) = r {
            // Tell "not empty" apart, which SFTP 3 can't say.
            if self.s.list(&p).is_ok_and(|l| !l.is_empty()) {
                return Err(Error::NotEmpty);
            }
            return self.chk(Err(e));
        }
        self.forget(n.id);
        Ok(())
    }
    fn rename(&mut self, n: &Node, to: u64, name: &str, _now: i64) -> Result<Node> {
        self.live()?;
        self.drop_handles_for(n.id);
        let from = self.path(n.id)?.to_string();
        let dest = self.child(to, name)?;
        if !self.s.posix_rename {
            // Plain SFTP rename refuses an existing target; replacing needs
            // posix-rename. Refuse rather than delete-then-rename (not atomic).
            if self.s.stat(&dest).is_ok() {
                return Err(Error::Exists);
            }
        }
        let r = self.s.rename(&from, &dest);
        self.chk(r)?;
        // A replaced target's id dies; the moved node keeps its id, and so
        // do its children under the new prefix.
        if let Some(&old) = self.ids.get(&dest) {
            if old != n.id {
                self.forget(old);
            }
        }
        self.ids.remove(&from);
        self.ids.insert(dest.clone(), n.id);
        self.paths[n.id as usize] = Some(dest.clone());
        let prefix = format!("{from}/");
        let under: Vec<(String, u64)> = self.ids.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| (k.clone(), *v)).collect();
        for (k, v) in under {
            let nk = format!("{dest}/{}", &k[prefix.len()..]);
            self.ids.remove(&k);
            self.ids.insert(nk.clone(), v);
            self.paths[v as usize] = Some(nk);
        }
        Ok(Node { id: n.id, name: name.to_string(), attrs: n.attrs })
    }
    fn sync(&mut self) -> Result<()> {
        if let Some((_, h)) = self.wr.take() {
            let r = self.s.fsync(&h);
            let _ = self.s.close(&h);
            self.chk(r)?;
        }
        Ok(())
    }
}

/// Mounts fusefs on `dir` with jaild's options (portcullis/jaild ffi.rs):
/// root and tests only (`--mnt`); jailed servers get the descriptor.
#[cfg(target_os = "freebsd")]
pub fn mount_self(dir: &str) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    let dev = std::fs::OpenOptions::new().read(true).write(true).open("/dev/fuse")?;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&dev).to_string();
    let opts: Vec<(&str, Option<&str>)> = vec![
        ("fstype", Some("fusefs")),
        ("fspath", Some(dir)),
        ("from", Some("/dev/fuse")),
        ("fd", Some(&fd)),
        ("allow_other", None),
        ("default_permissions", None),
        ("timeout=", Some("30")),
    ];
    let mut keep: Vec<CString> = Vec::new();
    let mut iov: Vec<libc::iovec> = Vec::new();
    for (k, v) in opts {
        let kc = CString::new(k).unwrap();
        iov.push(libc::iovec { iov_base: kc.as_ptr() as *mut _, iov_len: kc.as_bytes_with_nul().len() });
        keep.push(kc);
        match v {
            Some(v) => {
                let vc = CString::new(v).unwrap();
                iov.push(libc::iovec { iov_base: vc.as_ptr() as *mut _, iov_len: vc.as_bytes_with_nul().len() });
                keep.push(vc);
            }
            None => iov.push(libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }),
        }
    }
    // SAFETY: iov points into `keep`, alive across the call.
    let rc = unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as u32, libc::MNT_NOSUID | libc::MNT_NOEXEC) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(dev)
}

#[cfg(not(target_os = "freebsd"))]
pub fn mount_self(_dir: &str) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "--mnt needs FreeBSD"))
}

#[cfg(test)]
mod w15_tests {
    use super::*;

    #[test]
    fn http_chunk_overflow_ntlm_av_and_valid_name_guards() {
        assert_eq!(http::checked_chunk_end(5, usize::MAX - 2, 1024), None);
        assert_eq!(http::checked_chunk_end(11, 0, 10), None);
        assert_eq!(http::checked_chunk_end(5, 5, 10), Some(10));

        // Truncated AV pair length cannot wrap or panic.
        let truncated_av = [0x01, 0x00, 0x10, 0x00, 0xaa];
        assert!(ntlm::parse_av_pair(&truncated_av, 0).is_err());
        assert!(ntlm::parse_av_pair(&truncated_av, usize::MAX - 1).is_err());

        assert!(sftp::valid_name_bytes(b"doc.pdf"));
        assert!(!sftp::valid_name_bytes(b""));
        assert!(!sftp::valid_name_bytes(b"."));
        assert!(!sftp::valid_name_bytes(b".."));
        assert!(!sftp::valid_name_bytes(b"a/b"));
        assert!(!sftp::valid_name_bytes(b"a\0b"));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_http_checked_chunk_end_bounds_and_no_wrap() {
        let cur: usize = kani::any();
        let size: usize = kani::any();
        let limit: usize = kani::any();
        match http::checked_chunk_end(cur, size, limit) {
            Some(end) => {
                assert!(cur <= end);
                assert!(end <= limit);
                assert_eq!(end - cur, size);
            }
            None => {
                assert!(cur > limit || cur.checked_add(size).is_none_or(|e| e > limit));
            }
        }
    }

    #[kani::proof]
    fn prove_ntlm_parse_av_pair_bounds_and_no_overflow() {
        let buf: [u8; 12] = kani::any();
        let len: usize = kani::any();
        let at: usize = kani::any();
        kani::assume(len <= buf.len());
        if let Ok((_id, val, next)) = ntlm::parse_av_pair(&buf[..len], at) {
            assert!(at <= len.saturating_sub(4));
            assert!(next <= len);
            assert_eq!(next - (at + 4), val.len());
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_sftp_valid_name_bytes_enforces_invariants() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        let ok = sftp::valid_name_bytes(s);
        if ok {
            assert!(len >= 1);
            assert!(s != b"." && s != b"..");
            for i in 0..8 {
                if i < len {
                    assert!(buf[i] != b'/' && buf[i] != 0);
                }
            }
        }
    }
}

