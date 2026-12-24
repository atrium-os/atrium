//! Sealed Tessera sticks (tessera-encryption.md §7): what dispensatord
//! reads from a stick, and what it asks arcad.
//!
//! A stick is trusted only when it opens with a key this machine holds for
//! the session's person (device-assignment.md §4.6). dispensatord reads the
//! two superblock copies' fixed clear fields (magic, the SEALED bit, the
//! volume uuid and the key id: four fields at fixed offsets, nothing
//! variable) and asks arcad to load the key. Everything else, the HMAC
//! included, is checked by the kernel when it mounts: a header that lies
//! about its key id or uuid only fails that mount.
//!
//! arcad tells services apart by uid, and dispensatord is root, which arcad
//! serves no one as. So the arcad calls run in a child process as
//! [`VK_UID`] (`_dispensator-vk`), named in arcad's `ARCA_SERVICES` as
//! `dispensatord`; the child does one call and prints the answer.

/// The uid dispensatord's arcad calls run as.
pub const VK_UID: u32 = 65043;

pub const SECTOR: usize = 4096;
const MAGIC: &[u8; 8] = b"TESSERA1";
const INCOMPAT_SEALED: u32 = 1 << 1;
/// `TESSERA_FEATURE_BACKUP` (format.h): a backup disk (backup.md §12.9).
const FEATURE_BACKUP: u32 = 1 << 4;
const OFF_FEATURES: usize = 16;
const OFF_INCOMPAT: usize = 20;
const OFF_UUID: usize = 32;
const OFF_KEY_ID: usize = 264;
/// `key_slots[0]` (format.h): a recovery slot (§7.4) when its type is 3.
const OFF_SLOT0: usize = 280;
pub const SLOT_LEN: usize = 256;
const SLOT_RECOVERY: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    /// Not Tessera (FAT, exFAT, nothing): the FUSE server's.
    Other,
    /// Tessera, not sealed: the read-only FUSE reader's (§6.9).
    Plain,
    /// Sealed: only the kernel mounts it, with the key. `recovery`: it
    /// carries a recovery slot (§7.4). `backup`: a backup disk (backup.md
    /// §13.1), mounted for horreumd and never served to apps; the kernel's
    /// HMAC check at mount covers the bit, as it does the rest.
    Sealed { key_id: [u8; 16], uuid: [u8; 16], recovery: bool, backup: bool },
}

fn one(sb: &[u8]) -> Header {
    if sb.len() < SECTOR || &sb[..8] != MAGIC {
        return Header::Other;
    }
    let word = |o: usize| u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]]);
    let incompat = word(OFF_INCOMPAT);
    if incompat & INCOMPAT_SEALED == 0 {
        return Header::Plain;
    }
    Header::Sealed {
        key_id: sb[OFF_KEY_ID..OFF_KEY_ID + 16].try_into().unwrap(),
        uuid: sb[OFF_UUID..OFF_UUID + 16].try_into().unwrap(),
        recovery: sb[OFF_SLOT0] == SLOT_RECOVERY,
        backup: word(OFF_FEATURES) & FEATURE_BACKUP != 0,
    }
}

/// The recovery slot of the copy [`header`] chose, as bytes for arcad. Not
/// authenticated here: arcad's unwrap is bound to the uuid and key id, and
/// the kernel checks the HMAC over all of it at mount.
pub fn recovery_slot(first_two_sectors: &[u8]) -> Option<[u8; SLOT_LEN]> {
    let copy = |i: usize| first_two_sectors.get(i * SECTOR..(i + 1) * SECTOR).unwrap_or(&[]);
    let i = if matches!(one(copy(0)), Header::Sealed { .. }) { 0 } else { 1 };
    match one(copy(i)) {
        Header::Sealed { recovery: true, .. } => copy(i)[OFF_SLOT0..OFF_SLOT0 + SLOT_LEN].try_into().ok(),
        _ => None,
    }
}

/// What the first two sectors (superblock copies A and B) say. A copy that
/// says sealed wins: a stick with one sealed copy is never handed to a
/// reader that would refuse it anyway.
pub fn header(first_two_sectors: &[u8]) -> Header {
    let a = one(first_two_sectors.get(..SECTOR).unwrap_or(&[]));
    let b = one(first_two_sectors.get(SECTOR..2 * SECTOR).unwrap_or(&[]));
    match (a, b) {
        (s @ Header::Sealed { .. }, _) | (_, s @ Header::Sealed { .. }) => s,
        (Header::Plain, _) | (_, Header::Plain) => Header::Plain,
        _ => Header::Other,
    }
}

/// Where backup disks are mounted (backup.md §13.1): a root-only 0700
/// directory, never under /media, so no app or picker sees them.
pub const BACKUP_ROOT: &str = "/var/db/horreum";
/// horreumd's account: it lists the backup disks (and does nothing else here).
pub const HORREUM_ACCOUNT: &str = "_horreum";

/// A backup disk's mount point, by its volume uuid.
pub fn backup_mountpoint(uuid: &[u8; 16]) -> String {
    format!("{BACKUP_ROOT}/{}", hex(uuid))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()).collect()
}

pub fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut o = [0u8; 16];
    for (i, b) in o.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(o)
}

/// arcad's wire (arca/arcad/src/proto.rs): a request frame is
/// `u32 len | u16 op | body`, a reply `u32 len | u8 status | body`; a
/// string is `u32 len | bytes`.
pub mod arca {
    use std::io::{self, Read, Write};

    pub const SOCKET: &str = "/atrium/sockets/arca/arcad.sock";
    pub const VK_MINT: u16 = 0xB0;
    pub const VK_RECORD: u16 = 0xB2;
    pub const VK_FORGET: u16 = 0xB3;
    pub const VK_FIND: u16 = 0xB4;
    pub const VK_RECOVERY: u16 = 0xB5;
    pub const VK_ADOPT: u16 = 0xB6;
    pub const VK_OLDER: u16 = 0xB7;
    pub const VK_CURRENT: u16 = 0xB8;
    pub const GK_ADOPT: u16 = 0xBC;
    pub const GK_LOAD: u16 = 0xBD;
    pub const GK_DROP: u16 = 0xBE;
    pub const GK_NAMES: u16 = 0x1B0;
    pub const GK_STORE: u16 = 0x1B1;
    pub const OK: u8 = 0;
    pub const DENIED: u8 = 1;
    pub const LOCKED: u8 = 2;
    pub const NEEDS_VERIFICATION: u8 = 3;
    pub const MALFORMED: u8 = 4;
    pub const UNSUPPORTED: u8 = 12;

    #[derive(Default)]
    pub struct Body(pub Vec<u8>);
    impl Body {
        pub fn str(mut self, s: &str) -> Self {
            self.0.extend_from_slice(&(s.len() as u32).to_le_bytes());
            self.0.extend_from_slice(s.as_bytes());
            self
        }
        pub fn raw(mut self, b: &[u8]) -> Self {
            self.0.extend_from_slice(b);
            self
        }
        pub fn u64(mut self, v: u64) -> Self {
            self.0.extend_from_slice(&v.to_le_bytes());
            self
        }
    }

    pub fn call(s: &mut (impl Read + Write), op: u16, body: &[u8]) -> io::Result<(u8, Vec<u8>)> {
        s.write_all(&((2 + body.len()) as u32).to_le_bytes())?;
        s.write_all(&op.to_le_bytes())?;
        s.write_all(body)?;
        s.flush()?;
        let mut len = [0u8; 4];
        s.read_exact(&mut len)?;
        let n = u32::from_le_bytes(len) as usize;
        if !(1..=1 << 20).contains(&n) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame length"));
        }
        let mut b = vec![0u8; n];
        s.read_exact(&mut b)?;
        let st = b.remove(0);
        Ok((st, b))
    }

    /// `find USER KEYID UUID`, `mint USER PERSONA UUID LABEL`,
    /// `record USER PERSONA KEYID`, `recovery USER PERSONA KEYID UUID`,
    /// `older|current USER PERSONA KEYID UUID`, `forget USER PERSONA KEYID`,
    /// `adopt USER PERSONA KEYID UUID SLOT KEEP` (the code is `code`, which
    /// the child reads from its stdin, never its arguments; `held:HEX` is
    /// a handle from Arca's field instead), `gk-adopt|gk-drop USER PERSONA
    /// DISKUUID`, `gk-load USER DISKUUID` (backup.md §13.2): the
    /// request the child sends.
    pub fn request(args: &[String], code: &str) -> Option<(u16, Vec<u8>)> {
        let a = |i: usize| args.get(i).map(String::as_str);
        match (a(0)?, args.len()) {
            ("current", 5) => Some((VK_CURRENT, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).raw(&super::unhex16(a(4)?)?).0)),
            ("older", 5) => Some((VK_OLDER, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).raw(&super::unhex16(a(4)?)?).0)),
            ("recovery", 5) => Some((VK_RECOVERY, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).raw(&super::unhex16(a(4)?)?).0)),
            ("adopt", 7) => {
                let slot = super::unhex(a(5)?)?;
                if slot.len() != super::SLOT_LEN || code.is_empty() {
                    return None;
                }
                let keep = match a(6)? {
                    "keep" => 1u8,
                    "once" => 0,
                    _ => return None,
                };
                let body = Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).raw(&super::unhex16(a(4)?)?).raw(&slot).raw(&[keep]);
                // `held:HEX`: a handle for what was typed into Arca's own
                // field; arcad redeems it (no code is ever `held:`).
                Some((VK_ADOPT, match code.strip_prefix("held:") {
                    Some(h) => body.str("").raw(&super::unhex16(h)?).0,
                    None => body.str(code).0,
                }))
            }
            ("find", 4) => Some((VK_FIND, Body::default().str(a(1)?).raw(&super::unhex16(a(2)?)?).raw(&super::unhex16(a(3)?)?).u64(0).0)),
            ("mint", 5) => Some((VK_MINT, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).u64(0).str(a(4)?).0)),
            ("forget", 4) => Some((VK_FORGET, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).0)),
            ("gk-adopt", 4) | ("gk-drop", 4) => {
                let op = if a(0)? == "gk-adopt" { GK_ADOPT } else { GK_DROP };
                Some((op, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).0))
            }
            // The names text comes on stdin, in hex (it has newlines).
            ("gk-names", 4) => {
                let text = String::from_utf8(super::unhex(code)?).ok()?;
                let group: u64 = a(3)?.parse().ok()?;
                Some((GK_NAMES, Body::default().str(a(1)?).raw(&super::unhex16(a(2)?)?).u64(group).str(&text).0))
            }
            ("gk-store", 4) => Some((GK_STORE, Body::default().str(a(1)?).raw(&super::unhex16(a(2)?)?).raw(&a(3)?.parse::<u32>().ok()?.to_le_bytes()).0)),
            ("gk-load", 3) => Some((GK_LOAD, Body::default().str(a(1)?).raw(&super::unhex16(a(2)?)?).0)),
            ("record", 4) => Some((VK_RECORD, Body::default().str(a(1)?).str(a(2)?).raw(&super::unhex16(a(3)?)?).0)),
            _ => None,
        }
    }

    /// The child's one line: `ok <answer>` or `status <n>`. find answers
    /// the persona, mint the key id (hex), record the high-water mark.
    pub fn answer(op: u16, st: u8, body: &[u8]) -> String {
        if st != OK {
            return format!("status {st}");
        }
        match op {
            // The persona, then the stick's name in hex (any bytes).
            VK_FIND => match body.iter().position(|&b| b == 0) {
                Some(i) => format!("ok {} {}", String::from_utf8_lossy(&body[..i]), super::hex(&body[i + 1..])),
                None => format!("ok {}", String::from_utf8_lossy(body)),
            },
            VK_MINT if body.len() == 16 => format!("ok {}", super::hex(body)),
            VK_RECORD | VK_CURRENT if body.len() == 8 => format!("ok {}", u64::from_le_bytes(body.try_into().unwrap())),
            // The slot (hex), then the code.
            VK_RECOVERY if body.len() > super::SLOT_LEN && body[super::SLOT_LEN..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-') => {
                format!("ok {} {}", super::hex(&body[..super::SLOT_LEN]), String::from_utf8_lossy(&body[super::SLOT_LEN..]))
            }
            VK_OLDER | VK_FORGET | GK_DROP if body.is_empty() => "ok".into(),
            // The copy's key id, its group, the key uuid its blobs use.
            GK_ADOPT if body.len() == 40 => format!("ok {} {} {}", super::hex(&body[..16]), u64::from_le_bytes(body[16..24].try_into().unwrap()), super::hex(&body[24..])),
            // Then the disk's recovery-key slot and the recovery envelope
            // (backup.md §15 B4a, B4b), when the store made them.
            GK_ADOPT if body.len() > 40 + super::SLOT_LEN && body.len() <= 40 + super::SLOT_LEN + super::ENVELOPE_MAX => format!(
                "ok {} {} {} {} {}",
                super::hex(&body[..16]),
                u64::from_le_bytes(body[16..24].try_into().unwrap()),
                super::hex(&body[24..40]),
                super::hex(&body[40..40 + super::SLOT_LEN]),
                super::hex(&body[40 + super::SLOT_LEN..])
            ),
            // How many copies were loaded.
            GK_LOAD if body.len() >= 4 && (body.len() - 4) % 24 == 0 => format!("ok {}", u32::from_le_bytes(body[..4].try_into().unwrap())),
            // The stick's name from its recovery slot, in hex (any bytes).
            // The names' MAC.
            GK_NAMES if body.len() == 32 => format!("ok {}", super::hex(body)),
            // The copy's whole length, then this part in hex.
            GK_STORE if body.len() > 4 => format!("ok {} {}", u32::from_le_bytes(body[..4].try_into().unwrap()), super::hex(&body[4..])),
            VK_ADOPT if body.is_empty() => "ok".into(),
            VK_ADOPT if body.len() <= 64 => format!("ok {}", super::hex(body)),
            _ => "status 255".into(),
        }
    }
}

/// The largest recovery envelope arcad answers (arcad `horreum::ENVELOPE_MAX`
/// is 340 bytes).
pub const ENVELOPE_MAX: usize = 1024;

/// `GK_ADOPT`'s answer as the child prints it (`KEYID GROUP KEYUUID
/// [SLOT ENVELOPE]`): what `TESSERA_IOC_GROUP_ADOPT` needs, and what a new
/// computer restores from, if the person's store made it.
pub fn gk_adopt_answer(a: &str) -> Option<GkAdopted> {
    let mut w = a.split(' ');
    let key_id = unhex16(w.next()?)?;
    let group = w.next()?.parse().ok().filter(|&g| g != 0)?;
    let key_uuid = unhex16(w.next()?)?;
    let restore = match w.next() {
        None => None,
        Some(h) => {
            let slot: [u8; SLOT_LEN] = unhex(h)?.try_into().ok()?;
            let envelope = unhex(w.next()?).filter(|e| !e.is_empty() && e.len() <= ENVELOPE_MAX)?;
            Some(Restore { slot, envelope })
        }
    };
    w.next().is_none().then_some(GkAdopted { key_id, group, key_uuid, restore })
}

#[derive(Debug, PartialEq, Eq)]
pub struct GkAdopted {
    pub key_id: [u8; 16],
    pub group: u64,
    pub key_uuid: [u8; 16],
    pub restore: Option<Restore>,
}

/// What a backup disk keeps so a new computer can restore from it with the
/// recovery key: the slot that opens the disk (type 4, for the kernel to
/// store), and the persona's envelope.
#[derive(Debug, PartialEq, Eq)]
pub struct Restore {
    pub slot: [u8; SLOT_LEN],
    pub envelope: Vec<u8>,
}

/// Keep a recovery envelope as `.horreum/<group>.key` under the backup
/// disk's root `dir` (backup.md §15 B4a, L1): root's own 0700 directory,
/// then a fresh 0600 file written and synced, renamed over the old one,
/// and the directory synced. Nothing is followed: a link or a non-directory
/// in the way is an error.
pub fn keep_envelope(dir: &std::fs::File, group: u64, envelope: &[u8]) -> std::io::Result<()> {
    keep_horreum_file(dir, &format!("{group}.key"), envelope)
}

/// Keep the person's Arca store copy (backup.md §15.13) as
/// `.horreum/arca/<user>.store`: `arca` another of root's own 0700
/// directories, the file written as the envelopes are.
pub fn keep_store(dir: &std::fs::File, user: &str, bytes: &[u8]) -> std::io::Result<()> {
    if user.is_empty() || user.len() > 32 || !user.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.') || user.starts_with('.') {
        return Err(std::io::Error::other("not a user name"));
    }
    let h = horreum_dir(dir, true)?;
    let a = private_dir(&h, "arca", true)?;
    keep_in(&a, &format!("{user}.store"), bytes)
}

/// Keep a group's folder names (`BACKUP_NAMES`, backup.md §15.10) as
/// `.horreum/<group>.names`, the same way as its envelope.
pub fn keep_names(dir: &std::fs::File, group: u64, text: &str) -> std::io::Result<()> {
    keep_horreum_file(dir, &format!("{group}.names"), text.as_bytes())
}

/// The most bytes of names (64 lines of a 20-digit domain, a tab, 255
/// bytes and a newline fit).
pub const NAMES_TEXT_MAX: usize = 64 * 277;

/// The most bytes a names file holds: its first line, then the names.
pub const NAMES_FILE_MAX: u64 = (NAMES_HEADER.len() + 64 + 1 + NAMES_TEXT_MAX) as u64;

/// A names file starts `HORRNAM1 <mac>` (arcad's GK_NAMES, 64 hex digits),
/// a newline, then the names: the MAC is under the person's backup key, so
/// a disk's holder can't map an old folder onto another's name.
pub const NAMES_HEADER: &str = "HORRNAM1 ";

/// A names file's text from the names and arcad's MAC of them.
pub fn names_file(mac: &str, text: &str) -> String {
    format!("{NAMES_HEADER}{mac}\n{text}")
}

/// A names file's MAC (hex) and names, if it has the shape.
pub fn names_split(file: &str) -> Option<(&str, &str)> {
    let rest = file.strip_prefix(NAMES_HEADER)?;
    let (mac, text) = rest.split_once('\n')?;
    (mac.len() == 64 && mac.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())).then_some((mac, text))
}

/// Two MACs (hex) alike, in time that doesn't depend on where they differ.
pub fn same_mac(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Read `.horreum/<group>.names` under the backup disk's root `dir`: in
/// root's own private `.horreum`, never through a link, at most
/// [`NAMES_FILE_MAX`] bytes. None there is an empty answer.
pub fn read_names(dir: &std::fs::File, group: u64) -> std::io::Result<String> {
    use std::ffi::CString;
    use std::io::{Error, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    let h = match horreum_dir(dir, false) {
        Ok(h) => h,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let name = CString::new(format!("{group}.names")).unwrap();
    // SAFETY: `h` is open; the name is NUL-terminated; O_NOFOLLOW refuses a link.
    let fd = unsafe { libc::openat(h.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENOENT) { Ok(String::new()) } else { Err(e) };
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    if !f.metadata()?.is_file() {
        return Err(Error::other("the names are not a file"));
    }
    let mut text = String::new();
    f.take(NAMES_FILE_MAX + 1).read_to_string(&mut text)?;
    if text.len() as u64 > NAMES_FILE_MAX {
        return Err(Error::other("the names file is too long"));
    }
    Ok(text)
}

/// `.horreum` under `dir`, made if `make`: root's own 0700 directory,
/// opened without following a link.
fn horreum_dir(dir: &std::fs::File, make: bool) -> std::io::Result<std::fs::File> {
    private_dir(dir, ".horreum", make)
}

/// `name` under `dir`, made if `make`: root's own 0700 directory, opened
/// without following a link.
fn private_dir(dir: &std::fs::File, name: &str, make: bool) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::io::Error;
    use std::os::fd::{AsRawFd, FromRawFd};
    let last = || Error::last_os_error();
    let what = name.to_string();
    let name = CString::new(name).map_err(Error::other)?;
    // SAFETY: `dir` is an open descriptor; `name` is NUL-terminated.
    if make && unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 && Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
        return Err(last());
    }
    // SAFETY: as above; O_NOFOLLOW|O_DIRECTORY refuses a link or a file.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    let h = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = h.metadata()?;
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes nothing and cannot fail.
        let me = unsafe { libc::geteuid() };
        if meta.uid() != me || meta.mode() & 0o077 != 0 {
            return Err(Error::other(format!("{what} is not root's own private directory")));
        }
    }
    Ok(h)
}

/// Write `file` in `.horreum` under `dir`: a fresh 0600 file written and
/// synced, renamed over the old one, and the directory synced.
fn keep_horreum_file(dir: &std::fs::File, file: &str, bytes: &[u8]) -> std::io::Result<()> {
    keep_in(&horreum_dir(dir, true)?, file, bytes)
}

/// Write `file` in the open directory `h` the same way.
fn keep_in(h: &std::fs::File, file: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::io::{Error, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    let last = || Error::last_os_error();
    let mut nonce = [0u8; 8];
    std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut nonce))?;
    let tmp = CString::new(format!(".{file}.{}", hex(&nonce))).unwrap();
    let dst = CString::new(file).unwrap();
    // SAFETY: `h` is open; the name is fresh and NUL-terminated.
    let f = unsafe { libc::openat(h.as_raw_fd(), tmp.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if f < 0 {
        return Err(last());
    }
    // SAFETY: `f` was just opened and is owned by nothing else.
    let mut file = unsafe { std::fs::File::from_raw_fd(f) };
    let wrote = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    // SAFETY: both names are NUL-terminated, relative to the open `h`.
    if wrote.is_err() || unsafe { libc::renameat(h.as_raw_fd(), tmp.as_ptr(), h.as_raw_fd(), dst.as_ptr()) } != 0 {
        let e = wrote.err().unwrap_or_else(last);
        // SAFETY: as above.
        unsafe { libc::unlinkat(h.as_raw_fd(), tmp.as_ptr(), 0) };
        return Err(e);
    }
    h.sync_all()
}

/// `VK_FIND`'s answer as the child prints it (`PERSONA [LABELHEX]`): the
/// persona, and the name the stick was given, made fit to show (control
/// characters become spaces, at most 64 characters).
pub fn find_answer(a: &str) -> (String, String) {
    let (persona, label) = a.split_once(' ').unwrap_or((a, ""));
    (persona.to_string(), label_from_hex(label))
}

/// A stick's name sent as hex (`VK_FIND`, `VK_ADOPT`), made fit to show:
/// control characters become spaces, at most 64 characters, trimmed.
pub fn label_from_hex(h: &str) -> String {
    let bytes = (0..h.len() / 2).filter_map(|i| u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Vec<_>>();
    let label: String = String::from_utf8_lossy(&bytes).chars().map(|c| if c.is_control() { ' ' } else { c }).take(64).collect();
    label.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_key_copies_go_to_arcad_and_back() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let d = "d1".repeat(16);
        let (op, b) = arca::request(&s(&["gk-adopt", "alice", "work", &d]), "").unwrap();
        assert_eq!(op, arca::GK_ADOPT);
        assert_eq!(b, arca::Body::default().str("alice").str("work").raw(&[0xd1; 16]).0);
        assert_eq!(arca::request(&s(&["gk-drop", "alice", "work", &d]), "").unwrap().0, arca::GK_DROP);
        assert!(arca::request(&s(&["gk-adopt", "alice", "work", "zz"]), "").is_none(), "not a uuid");
        let (op, b) = arca::request(&s(&["gk-load", "alice", &d]), "").unwrap();
        assert_eq!((op, b), (arca::GK_LOAD, arca::Body::default().str("alice").raw(&[0xd1; 16]).0));

        let mut r = vec![0xaa; 16];
        r.extend_from_slice(&7u64.to_le_bytes());
        r.extend_from_slice(&[0x5a; 16]);
        let line = arca::answer(arca::GK_ADOPT, arca::OK, &r);
        let k = |restore| Some(GkAdopted { key_id: [0xaa; 16], group: 7, key_uuid: [0x5a; 16], restore });
        assert_eq!(gk_adopt_answer(line.strip_prefix("ok ").unwrap()), k(None));
        r.extend_from_slice(&[0x04; SLOT_LEN]);
        assert_eq!(arca::answer(arca::GK_ADOPT, arca::OK, &r), "status 255", "a slot with no envelope");
        r.extend_from_slice(&[0xe1; 340]);
        let line = arca::answer(arca::GK_ADOPT, arca::OK, &r);
        assert_eq!(gk_adopt_answer(line.strip_prefix("ok ").unwrap()), k(Some(Restore { slot: [0x04; SLOT_LEN], envelope: vec![0xe1; 340] })));
        r.resize(40 + SLOT_LEN + ENVELOPE_MAX + 1, 0);
        assert_eq!(arca::answer(arca::GK_ADOPT, arca::OK, &r), "status 255", "an envelope over the bound");
        let (a, u) = ("aa".repeat(16), "5a".repeat(16));
        assert!(gk_adopt_answer(&format!("{a} 7 {u} zz")).is_none());
        assert!(gk_adopt_answer(&format!("{a} 7 {u} {}", "04".repeat(SLOT_LEN))).is_none(), "a slot alone");
        assert!(gk_adopt_answer(&format!("{a} 7 {u} {} e1", "04".repeat(255))).is_none(), "a short slot");
        assert!(gk_adopt_answer(&format!("{a} 7 {u} {} e1e1 x", "04".repeat(SLOT_LEN))).is_none());
        assert_eq!(arca::answer(arca::GK_ADOPT, arca::OK, &r[..39]), "status 255");
        assert!(gk_adopt_answer(&format!("{} 0 {}", "aa".repeat(16), "5a".repeat(16))).is_none(), "group 0 is no key group");
        let mut l = 1u32.to_le_bytes().to_vec();
        l.extend_from_slice(&[0; 24]);
        assert_eq!(arca::answer(arca::GK_LOAD, arca::OK, &l), "ok 1");
        assert_eq!(arca::answer(arca::GK_LOAD, arca::OK, &l[..20]), "status 255");
    }

    #[test]
    fn an_envelope_is_kept_privately_and_replaced_whole() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tempfile_dir();
        let dir = std::fs::File::open(&d).unwrap();
        keep_envelope(&dir, 7, b"first").unwrap();
        let k = d.join(".horreum/7.key");
        assert_eq!(std::fs::read(&k).unwrap(), b"first");
        assert_eq!(std::fs::metadata(&k).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(d.join(".horreum")).unwrap().mode() & 0o777, 0o700);
        keep_envelope(&dir, 7, b"second").unwrap();
        assert_eq!(std::fs::read(&k).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(d.join(".horreum")).unwrap().count(), 1, "no temporary left");
        // A group-writable directory or a link in the way is refused.
        std::fs::set_permissions(d.join(".horreum"), std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(keep_envelope(&dir, 7, b"x").is_err());
        let e = tempfile_dir();
        std::os::unix::fs::symlink(&d, e.join(".horreum")).unwrap();
        assert!(keep_envelope(&std::fs::File::open(&e).unwrap(), 7, b"x").is_err());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&e);
    }

    #[test]
    fn folder_names_are_kept_beside_the_envelope_and_read_back_bounded() {
        let d = tempfile_dir();
        let dir = std::fs::File::open(&d).unwrap();
        assert_eq!(read_names(&dir, 7).unwrap(), "", "none yet");
        keep_names(&dir, 7, "3\tDocuments\n").unwrap();
        keep_envelope(&dir, 7, b"env").unwrap();
        assert_eq!(read_names(&dir, 7).unwrap(), "3\tDocuments\n");
        assert_eq!(std::fs::read(d.join(".horreum/7.key")).unwrap(), b"env");
        assert_eq!(read_names(&dir, 8).unwrap(), "", "another group's");
        // Too long, or a link in its place: refused.
        std::fs::write(d.join(".horreum/9.names"), "x".repeat(NAMES_FILE_MAX as usize + 1)).unwrap();
        assert!(read_names(&dir, 9).is_err());
        std::os::unix::fs::symlink(d.join(".horreum/7.key"), d.join(".horreum/10.names")).unwrap();
        assert!(read_names(&dir, 10).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_store_copy_is_kept_in_its_own_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile_dir();
        let dir = std::fs::File::open(&d).unwrap();
        keep_store(&dir, "alice", b"copy").unwrap();
        keep_store(&dir, "alice", b"copy 2").unwrap();
        assert_eq!(std::fs::read(d.join(".horreum/arca/alice.store")).unwrap(), b"copy 2");
        assert_eq!(std::fs::metadata(d.join(".horreum/arca")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(d.join(".horreum/arca/alice.store")).unwrap().permissions().mode() & 0o777, 0o600);
        for bad in ["", "../x", ".alice", "a/b"] {
            assert!(keep_store(&dir, bad, b"x").is_err(), "{bad:?}");
        }
        std::fs::set_permissions(d.join(".horreum/arca"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(keep_store(&dir, "alice", b"x").is_err(), "a folder others can read");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (op, b) = arca::request(&s(&["gk-store", "alice", &hex(&[0xd1; 16]), "49152"]), "").unwrap();
        assert_eq!((op, b), (arca::GK_STORE, arca::Body::default().str("alice").raw(&[0xd1; 16]).raw(&49152u32.to_le_bytes()).0));
        assert_eq!(arca::answer(arca::GK_STORE, arca::OK, &[9, 0, 0, 0, 0xab]), "ok 9 ab");
        assert_eq!(arca::answer(arca::GK_STORE, arca::OK, &[9, 0, 0, 0]), "status 255");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_names_file_carries_its_mac_first_and_the_names_go_to_arcad_in_hex() {
        let mac = "ab".repeat(32);
        let f = names_file(&mac, "3\tDocuments\n5\tPictures\n");
        assert_eq!(names_split(&f), Some((mac.as_str(), "3\tDocuments\n5\tPictures\n")));
        assert_eq!(names_split("3\tDocuments\n"), None, "an older file without a MAC");
        assert_eq!(names_split(&names_file(&"AB".repeat(32), "")), None);
        assert_eq!(names_split(&names_file("ab", "")), None);
        assert!(same_mac(&mac, &mac) && !same_mac(&mac, &"ac".repeat(32)) && !same_mac(&mac, "ab"));
        assert!((NAMES_FILE_MAX as usize) >= names_file(&mac, &"x".repeat(NAMES_TEXT_MAX)).len());
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (op, b) = arca::request(&s(&["gk-names", "alice", &hex(&[0xd1; 16]), "7"]), &hex(b"3\tA\n")).unwrap();
        assert_eq!((op, b), (arca::GK_NAMES, arca::Body::default().str("alice").raw(&[0xd1; 16]).u64(7).str("3\tA\n").0));
        assert!(arca::request(&s(&["gk-names", "alice", &hex(&[0xd1; 16]), "7"]), "zz").is_none());
        assert_eq!(arca::answer(arca::GK_NAMES, arca::OK, &[0xab; 32]), format!("ok {mac}"));
        assert_eq!(arca::answer(arca::GK_NAMES, arca::OK, &[0xab; 31]), "status 255");
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let mut n = [0u8; 8];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").unwrap(), &mut n).unwrap();
        let p = std::env::temp_dir().join(format!("keep-envelope-{}", hex(&n)));
        std::fs::create_dir(&p).unwrap();
        p
    }

    fn sb(sealed: bool) -> Vec<u8> {
        let mut b = vec![0u8; SECTOR];
        b[..8].copy_from_slice(MAGIC);
        if sealed {
            b[OFF_INCOMPAT] = 2;
            b[OFF_UUID..OFF_UUID + 16].copy_from_slice(&[0xa0; 16]);
            b[OFF_KEY_ID..OFF_KEY_ID + 16].copy_from_slice(&[0x11; 16]);
        }
        b
    }

    #[test]
    fn reads_the_clear_fields() {
        // The bytes tessera-mkfs-sealed wrote for key id 0011..ff, uuid
        // a0a1..af (od of a real image, 2026-11-17).
        let mut real = vec![0u8; SECTOR];
        real[..8].copy_from_slice(b"TESSERA1");
        real[8] = 1;
        real[16] = 9;
        real[20] = 2;
        real[24] = 1;
        for i in 0..16 {
            real[32 + i] = 0xa0 + i as u8;
            real[264 + i] = (i as u8) * 0x11;
        }
        real[256] = 1;
        real[259] = 1;
        let two = [real.clone(), real].concat();
        assert_eq!(
            header(&two),
            Header::Sealed {
                key_id: unhex16("00112233445566778899aabbccddeeff").unwrap(),
                uuid: unhex16("a0a1a2a3a4a5a6a7a8a9aaabacadaeaf").unwrap(),
                recovery: false,
                backup: false,
            }
        );
    }

    #[test]
    fn either_copy_and_the_rest() {
        let s = Header::Sealed { key_id: [0x11; 16], uuid: [0xa0; 16], recovery: false, backup: false };
        assert_eq!(header(&[sb(true), sb(true)].concat()), s);
        assert_eq!(header(&[vec![0; SECTOR], sb(true)].concat()), s, "copy A damaged");
        assert_eq!(header(&[sb(false), sb(true)].concat()), s, "one sealed copy is enough");
        assert_eq!(header(&[sb(false), sb(false)].concat()), Header::Plain);
        assert_eq!(header(&[vec![0xeb; SECTOR], vec![0; SECTOR]].concat()), Header::Other);
        assert_eq!(header(&[0u8; 100]), Header::Other, "short read");
        assert_eq!(header(&[]), Header::Other);
        // A backup disk: feature bit 4 of the word at 16.
        let mut b = sb(true);
        b[OFF_FEATURES] |= 1 << 4;
        assert!(matches!(header(&[b.clone(), b].concat()), Header::Sealed { backup: true, .. }));
    }

    #[test]
    fn backup_mount_points() {
        assert_eq!(backup_mountpoint(&[0xab; 16]), format!("{BACKUP_ROOT}/{}", "ab".repeat(16)));
    }

    #[test]
    fn arca_requests_and_answers() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let k = "00112233445566778899aabbccddeeff";
        let (op, b) = arca::request(&s(&["find", "alice", k, k]), "").unwrap();
        assert_eq!(op, arca::VK_FIND);
        assert_eq!(b.len(), 4 + 5 + 16 + 16 + 8);
        let (op, b) = arca::request(&s(&["mint", "alice", "work", k, "Work stick"]), "").unwrap();
        assert_eq!(op, arca::VK_MINT);
        assert_eq!(b.len(), 9 + 8 + 16 + 8 + 4 + 10);
        assert!(arca::request(&s(&["mint", "alice", "work", "zz", "x"]), "").is_none());
        assert!(arca::request(&s(&["release", "x"]), "").is_none());
        assert_eq!(arca::answer(arca::VK_FIND, 0, b"work"), "ok work");
        assert_eq!(arca::answer(arca::VK_FIND, 0, b"work\0Hi"), "ok work 4869");
        assert_eq!(arca::answer(arca::VK_ADOPT, 0, b""), "ok");
        assert_eq!(arca::answer(arca::VK_ADOPT, 0, b"Hi"), "ok 4869");
        assert_eq!(label_from_hex("486901"), "Hi");
        assert_eq!(find_answer("work 4869"), ("work".to_string(), "Hi".to_string()));
        assert_eq!(find_answer("work"), ("work".to_string(), String::new()));
        assert_eq!(find_answer("work 410a42"), ("work".to_string(), "A B".to_string()));
        assert_eq!(arca::answer(arca::VK_MINT, 0, &[0x11; 16]), format!("ok {}", "11".repeat(16)));
        assert_eq!(arca::answer(arca::VK_RECORD, 0, &57u64.to_le_bytes()), "ok 57");
        assert_eq!(arca::answer(arca::VK_FIND, arca::DENIED, b""), "status 1");
        // A reply that isn't the expected shape is never taken for a key id.
        assert_eq!(arca::answer(arca::VK_MINT, 0, &[0; 32]), "status 255");
    }

    #[test]
    fn recovery_slots_and_their_requests() {
        let mut a = sb(true);
        a[OFF_SLOT0] = 3;
        a[OFF_SLOT0 + 1] = 1;
        a[OFF_SLOT0 + 255] = 0xee;
        let two = [a.clone(), a.clone()].concat();
        assert!(matches!(header(&two), Header::Sealed { recovery: true, .. }));
        let slot = recovery_slot(&two).unwrap();
        assert_eq!((slot[0], slot[255]), (3, 0xee));
        assert_eq!(recovery_slot(&[sb(true), sb(true)].concat()), None);
        assert_eq!(recovery_slot(&[vec![0; SECTOR], a.clone()].concat()).unwrap()[255], 0xee, "copy A damaged");
        assert_eq!(recovery_slot(&[sb(false), sb(false)].concat()), None);

        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let k = "00112233445566778899aabbccddeeff";
        let h = hex(&slot);
        let (op, b) = arca::request(&s(&["adopt", "alice", "personal", k, k, &h, "keep"]), "ABCDE-FGHJK").unwrap();
        assert_eq!(op, arca::VK_ADOPT);
        assert_eq!(b.len(), 4 + 5 + 4 + 8 + 16 + 16 + 256 + 1 + 4 + 11);
        assert!(arca::request(&s(&["adopt", "alice", "personal", k, k, &h, "keep"]), "").is_none(), "no code");
        // A handle from Arca's field: an empty code, then the handle.
        let (_, held) = arca::request(&s(&["adopt", "alice", "personal", k, k, &h, "keep"]), &format!("held:{k}")).unwrap();
        assert_eq!(held.len(), 4 + 5 + 4 + 8 + 16 + 16 + 256 + 1 + 4 + 16);
        assert_eq!(&held[held.len() - 20..held.len() - 16], &[0, 0, 0, 0]);
        assert!(arca::request(&s(&["adopt", "alice", "personal", k, k, &h, "keep"]), "held:zz").is_none());
        assert!(arca::request(&s(&["adopt", "alice", "personal", k, k, "00", "keep"]), "x").is_none(), "short slot");
        assert!(arca::request(&s(&["adopt", "alice", "personal", k, k, &h, "maybe"]), "x").is_none());
        assert!(arca::request(&s(&["recovery", "alice", "personal", k, k]), "").is_some());
        let mut reply = slot.to_vec();
        reply.extend_from_slice(b"ABCDE-FGHJK");
        assert_eq!(arca::answer(arca::VK_RECOVERY, 0, &reply), format!("ok {h} ABCDE-FGHJK"));
        reply.push(b' ');
        assert_eq!(arca::answer(arca::VK_RECOVERY, 0, &reply), "status 255", "nothing but a code after the slot");
        assert_eq!(arca::answer(arca::VK_ADOPT, 0, b""), "ok");
    }

    #[test]
    fn the_wire_round_trips() {
        struct Pipe(std::io::Cursor<Vec<u8>>, Vec<u8>);
        impl std::io::Read for Pipe {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(b)
            }
        }
        impl std::io::Write for Pipe {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1.write(b)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut reply = 5u32.to_le_bytes().to_vec();
        reply.push(0);
        reply.extend_from_slice(b"work");
        let mut p = Pipe(std::io::Cursor::new(reply), Vec::new());
        assert_eq!(arca::call(&mut p, arca::VK_FIND, b"xy").unwrap(), (0, b"work".to_vec()));
        assert_eq!(p.1, [4, 0, 0, 0, 0xb4, 0, b'x', b'y']);
    }
}
