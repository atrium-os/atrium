//! Mode 7: setup's half of a restore from a backup disk (backup.md §15.7
//! steps 1 to 4), `atrium-oobe --restore-begin --disk DEV --recovery-file F
//! [--oobe-file F]`, as root before the first account's store exists.
//!
//! It reads the disk's superblock (uuid, key id, its key slots), has arcad
//! open the type 4 slot with the typed recovery key and load the disk's key
//! (RS_BEGIN, on arcad's setup socket), mounts the disk read-only at a
//! root-only directory, hands arcad each `.horreum/<group>.key`
//! (RS_ENVELOPE), and unmounts. arcad then holds the restore; the ordinary
//! `--first-boot-cli --recovery-in F` seals the account with the same
//! recovery key, and arcad imports the restored keys at that V_CREATE.
//! Anything that fails ends the restore (RS_END).

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use arcad::client::{ClientError, SetupLink};
use arcad::horreum::{ENVELOPE_MAX, SLOT_LEN};
use arcad::proto::{rs_op, status};
use ostiarius::recovery::derive_recovery_key_from_code;

use crate::first_boot::{read_secret_file, SecretString, MAX_RECOVERY_FILE_BYTES};
use crate::oobe_config::read_oobe_pending;

const SECTOR: usize = 4096;
const MAGIC: &[u8; 8] = b"TESSERA1";
const INCOMPAT_SEALED: u32 = 1 << 1;
/// `TESSERA_FEATURE_BACKUP` (format.h).
const FEATURE_BACKUP: u32 = 1 << 4;
const OFF_FEATURES: usize = 16;
const OFF_INCOMPAT: usize = 20;
const OFF_GENERATION: usize = 24;
const OFF_UUID: usize = 32;
const OFF_KEY_ID: usize = 264;
/// `key_slots[8]` (format.h), 256 bytes each.
const OFF_SLOTS: usize = 280;
const SLOTS: usize = 8;
/// `TESSERA_KEY_SLOT_RECOVERY_KEY`: a person's recovery-key slot (§15.6).
const SLOT_RECOVERY_KEY: u8 = 4;

/// What setup reads from a backup disk's superblock: four fixed fields,
/// not authenticated here. arcad's slot open is bound to the uuid and key
/// id, and the kernel checks the superblock's HMAC when it mounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskHeader {
    pub uuid: [u8; 16],
    pub key_id: [u8; 16],
    /// Its recovery-key slots (type 4), one per person backed up to it.
    pub slots: Vec<[u8; SLOT_LEN]>,
}

fn word(sb: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]])
}

fn one(sb: &[u8]) -> Result<(u64, DiskHeader), &'static str> {
    if sb.len() < SECTOR || &sb[..8] != MAGIC {
        return Err("it is not a Tessera disk");
    }
    if word(sb, OFF_INCOMPAT) & INCOMPAT_SEALED == 0 || word(sb, OFF_FEATURES) & FEATURE_BACKUP == 0 {
        return Err("it is not an Atrium backup disk");
    }
    let mut h = DiskHeader { uuid: [0; 16], key_id: [0; 16], slots: Vec::new() };
    h.uuid.copy_from_slice(&sb[OFF_UUID..OFF_UUID + 16]);
    h.key_id.copy_from_slice(&sb[OFF_KEY_ID..OFF_KEY_ID + 16]);
    for i in 0..SLOTS {
        let s = &sb[OFF_SLOTS + i * SLOT_LEN..OFF_SLOTS + (i + 1) * SLOT_LEN];
        if s[0] == SLOT_RECOVERY_KEY {
            let mut a = [0u8; SLOT_LEN];
            a.copy_from_slice(s);
            h.slots.push(a);
        }
    }
    if h.slots.is_empty() {
        return Err("it was made before restoring on a new computer was possible: it restores only on the computer that made it");
    }
    let g = u64::from_le_bytes(sb[OFF_GENERATION..OFF_GENERATION + 8].try_into().map_err(|_| "short superblock")?);
    Ok((g, h))
}

/// The first two sectors (superblock copies A and B): of the copies that
/// read as a backup disk's, the newer generation, as the kernel picks.
/// Nothing here is trusted: arcad's slot open is bound to the uuid and key
/// id, and the kernel checks the chosen copy's HMAC at mount.
pub fn disk_header(first_two_sectors: &[u8]) -> Result<DiskHeader, &'static str> {
    let a = one(first_two_sectors.get(..SECTOR).unwrap_or(&[]));
    let b = one(first_two_sectors.get(SECTOR..2 * SECTOR).unwrap_or(&[]));
    match (a, b) {
        (Ok((ga, ha)), Ok((gb, hb))) => Ok(if gb > ga { hb } else { ha }),
        (Ok((_, h)), Err(_)) | (Err(_), Ok((_, h))) => Ok(h),
        (Err(e), Err(_)) => Err(e),
    }
}

/// The first app uid (Opifex's registry, 50000 up); service accounts sit
/// above it, at 65000 up.
pub const APP_UID_BASE: u32 = 50000;

/// No person's account exists but `allowed` (the one this setup made, or
/// is about to make): a passwd with any other person's uid (1000 up to the
/// app uids) refuses. Service and app accounts don't count (§15.7 review
/// (a), B4c-M2; arcad's own mark is the other half).
pub fn passwd_allows_restore(passwd: &str, allowed: &str) -> Result<(), String> {
    for line in passwd.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        let mut f = line.split(':');
        let (Some(name), _, Some(uid)) = (f.next(), f.next(), f.next()) else {
            return Err(format!("passwd line not understood: {line:?}"));
        };
        let Ok(uid) = uid.parse::<u32>() else {
            return Err(format!("passwd line not understood: {line:?}"));
        };
        if (1000..APP_UID_BASE).contains(&uid) && name != allowed {
            return Err(format!("{name} already has an account here: a backup restores only on a new computer"));
        }
    }
    Ok(())
}

/// `.horreum/<group>.key` names: a decimal group id from 1, nothing else.
pub fn envelope_group(name: &str) -> Option<u64> {
    let g = name.strip_suffix(".key")?;
    if g.is_empty() || g.len() > 20 || !g.bytes().all(|b| b.is_ascii_digit()) || g.starts_with('0') {
        return None;
    }
    g.parse().ok()
}

/// What setup needs from the machine; [`System`] is the real one.
pub trait RestoreOps {
    fn read_sectors(&self, dev: &Path) -> io::Result<Vec<u8>>;
    fn passwd(&self) -> io::Result<String>;
    /// Mount `dev` read-only, nosuid, noexec at a fresh root-only directory.
    fn mount_ro(&self, dev: &Path) -> io::Result<PathBuf>;
    fn unmount(&self, dir: &Path);
    /// The uuids of this machine's own Tessera volumes: never restored from.
    fn own_volumes(&self) -> Vec<[u8; 16]> {
        Vec::new()
    }
    /// Whose `.horreum` folder is trusted: root.
    fn owner(&self) -> u32 {
        0
    }
}

/// arcad's setup socket, or a stand-in for tests.
pub trait RestoreArca {
    fn begin(&self, recovery: &[u8; 32], h: &DiskHeader) -> Result<(), ClientError>;
    fn envelope(&self, disk: &[u8; 16], group: u64, bytes: &[u8]) -> Result<(String, String), ClientError>;
    fn end(&self) -> Result<(), ClientError>;
    fn store(&self, blob: &[u8]) -> Result<(u64, Vec<String>), ClientError>;
}

impl RestoreArca for SetupLink {
    fn begin(&self, recovery: &[u8; 32], h: &DiskHeader) -> Result<(), ClientError> {
        SetupLink::begin(self, recovery, &h.uuid, &h.key_id, &h.slots)
    }
    fn envelope(&self, disk: &[u8; 16], group: u64, bytes: &[u8]) -> Result<(String, String), ClientError> {
        SetupLink::envelope(self, disk, group, bytes)
    }
    fn end(&self) -> Result<(), ClientError> {
        SetupLink::end(self)
    }
    fn store(&self, blob: &[u8]) -> Result<(u64, Vec<String>), ClientError> {
        SetupLink::store(self, blob)
    }
}

/// What arcad now holds for the restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub user: String,
    pub personas: Vec<String>,
    /// Key files that didn't open with this card: another person's on a
    /// shared disk, or damaged.
    pub skipped: usize,
    /// The person's passwords and keys (backup.md §15.13): when the copy
    /// was made (Unix ns) and the personas that come back locked; None if
    /// the disk has no copy, which setup says before the account is made.
    pub store: Option<(u64, Vec<String>)>,
}

/// `.horreum/arca/<user>.store` under `root`, if there is one: the same
/// rules as the key files (root's own folders, no links, a regular file,
/// within arcad's cap).
pub fn read_store_copy(root: &Path, owner: u32, user: &str) -> Result<Option<Vec<u8>>, String> {
    let dir = root.join(".horreum").join("arca");
    let m = match fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    if !m.is_dir() || m.uid() != owner || m.mode() & 0o077 != 0 {
        return Err(format!("{} is not root's own folder", dir.display()));
    }
    let max = arcad::horreum::STORE_MAX as u64;
    let p = dir.join(format!("{user}.store"));
    let mut f = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let fm = f.metadata().map_err(|e| format!("{}: {e}", p.display()))?;
    if !fm.is_file() || fm.len() > max {
        return Err(format!("{} is not a store copy", p.display()));
    }
    let mut b = Vec::with_capacity(fm.len() as usize);
    f.by_ref().take(max + 1).read_to_end(&mut b).map_err(|e| format!("{}: {e}", p.display()))?;
    if b.len() as u64 > max {
        return Err(format!("{} is not a store copy", p.display()));
    }
    Ok(Some(b))
}

fn refused(what: &str, e: ClientError) -> String {
    match e {
        ClientError::Refused(status::WRONG_ROOT) => format!("{what}: this recovery key is not one this disk was backed up with"),
        ClientError::Refused(status::DENIED) => format!("{what}: refused (an account was made here already, or a restore is running)"),
        ClientError::Refused(st) => format!("{what}: arcad answered {st}"),
        ClientError::TooManyGuesses(left) => format!("{what}: too many wrong passcodes: wait {} s", left.as_secs()),
        ClientError::Io(e) => format!("{what}: arcad: {e}"),
        ClientError::Derive => format!("{what}: arcad's answer was not understood"),
    }
}

/// Read every `.horreum/<group>.key` under `root` (at most
/// [`rs_op::MAX_ENVELOPES`], each at most [`ENVELOPE_MAX`] bytes, no links,
/// regular files only, the directory `owner`'s own: root's on a real disk).
pub fn read_envelopes(root: &Path, owner: u32) -> Result<Vec<(u64, Vec<u8>)>, String> {
    let dir = root.join(".horreum");
    let m = fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !m.is_dir() || m.uid() != owner {
        return Err(format!("{} is not root's own folder", dir.display()));
    }
    let mut out = Vec::new();
    for e in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = e.file_name();
        let Some(group) = name.to_str().and_then(envelope_group) else { continue };
        if out.len() >= rs_op::MAX_ENVELOPES {
            return Err(format!("{} has more than {} keys", dir.display(), rs_op::MAX_ENVELOPES));
        }
        let p = e.path();
        let mut f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&p)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        let fm = f.metadata().map_err(|e| format!("{}: {e}", p.display()))?;
        if !fm.is_file() || fm.len() > ENVELOPE_MAX as u64 {
            return Err(format!("{} is not a key file", p.display()));
        }
        let mut b = Vec::with_capacity(fm.len() as usize);
        f.by_ref().take(ENVELOPE_MAX as u64 + 1).read_to_end(&mut b).map_err(|e| format!("{}: {e}", p.display()))?;
        if b.len() > ENVELOPE_MAX {
            return Err(format!("{} is not a key file", p.display()));
        }
        out.push((group, b));
    }
    out.sort_by_key(|(g, _)| *g);
    Ok(out)
}

/// Steps 1 to 4. `user`: the account this setup makes (oobe-pending's);
/// the disk's backups must be that person's. On any failure the restore is
/// ended again.
pub fn begin_restore(
    dev: &Path,
    recovery_code: &str,
    user: &str,
    ops: &dyn RestoreOps,
    arca: &dyn RestoreArca,
) -> Result<Begun, String> {
    passwd_allows_restore(&ops.passwd().map_err(|e| format!("passwd: {e}"))?, user)?;
    let sectors = ops.read_sectors(dev).map_err(|e| format!("{}: {e}", dev.display()))?;
    let h = disk_header(&sectors).map_err(|e| format!("{}: {e}", dev.display()))?;
    if ops.own_volumes().contains(&h.uuid) {
        return Err(format!("{} is this computer's own disk", dev.display()));
    }
    let key = derive_recovery_key_from_code(recovery_code).map_err(|e| format!("recovery key: {e}"))?;
    arca.begin(key.as_bytes(), &h).map_err(|e| refused("opening the disk", e))?;
    drop(key);
    let r = (|| {
        let dir = ops.mount_ro(dev).map_err(|e| format!("mounting {}: {e}", dev.display()))?;
        let r = hand_over(&dir, &h, user, ops, arca);
        ops.unmount(&dir);
        r
    })();
    if r.is_err() {
        let _ = arca.end();
    }
    r
}

/// Steps 3 and 4 on the mounted disk: each key file, then the person's
/// store copy.
fn hand_over(dir: &Path, h: &DiskHeader, user: &str, ops: &dyn RestoreOps, arca: &dyn RestoreArca) -> Result<Begun, String> {
    {
        let found = read_envelopes(dir, ops.owner())?;
        if found.is_empty() {
            return Err("the disk holds no one's keys for a new computer".to_string());
        }
        let mut begun = Begun { user: String::new(), personas: Vec::new(), skipped: 0, store: None };
        let mut seen = BTreeSet::new();
        for (group, bytes) in found {
            match arca.envelope(&h.uuid, group, &bytes) {
                Ok((u, p)) => {
                    if begun.user.is_empty() {
                        begun.user = u;
                    } else if begun.user != u {
                        return Err(format!("the disk holds {u}'s backups too: arcad should have refused"));
                    }
                    if seen.insert(p.clone()) {
                        begun.personas.push(p);
                    }
                }
                // Another person's key on a shared disk, sealed to another
                // recovery key: not this restore's.
                Err(ClientError::Refused(status::WRONG_ROOT)) => begun.skipped += 1,
                Err(e) => return Err(refused(&format!("key {group}"), e)),
            }
        }
        if begun.personas.is_empty() {
            // The card opened the disk's slot, so these are this person's
            // backups: none opening is damage, not someone else's.
            return Err(format!("this recovery key opens the disk, but none of its {} key files does: they are damaged", begun.skipped));
        }
        if begun.user != user {
            return Err(format!("the disk's backups are {}'s, and this computer is being set up for {user}", begun.user));
        }
        if let Some(blob) = read_store_copy(dir, ops.owner(), user)? {
            begun.store = Some(arca.store(&blob).map_err(|e| refused("passwords and keys", e))?);
        }
        Ok(begun)
    }
}

/// The real machine (FreeBSD; root).
pub struct System {
    /// Where the mount points are made (root-only, 0700).
    pub mount_parent: PathBuf,
}

impl Default for System {
    fn default() -> Self {
        System { mount_parent: PathBuf::from("/var/db/atrium/restore") }
    }
}

impl RestoreOps for System {
    fn read_sectors(&self, dev: &Path) -> io::Result<Vec<u8>> {
        use std::os::unix::fs::FileTypeExt;
        if dev.parent() != Some(Path::new("/dev")) {
            return Err(io::Error::other("not a disk under /dev"));
        }
        let mut f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(dev)?;
        if !f.metadata()?.file_type().is_char_device() {
            return Err(io::Error::other("not a disk"));
        }
        let mut b = vec![0u8; 2 * SECTOR];
        f.read_exact(&mut b)?;
        Ok(b)
    }
    fn passwd(&self) -> io::Result<String> {
        fs::read_to_string("/etc/passwd")
    }
    fn mount_ro(&self, dev: &Path) -> io::Result<PathBuf> {
        match fs::DirBuilder::new().mode(0o700).create(&self.mount_parent) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let m = fs::symlink_metadata(&self.mount_parent)?;
        if !m.is_dir() || m.uid() != 0 || m.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(format!("{} is not a root-only folder", self.mount_parent.display())));
        }
        let mut n = [0u8; 8];
        ostiarius::recovery::fill_random(&mut n).map_err(|e| io::Error::other(format!("random: {e}")))?;
        let dir = self.mount_parent.join(n.iter().map(|b| format!("{b:02x}")).collect::<String>());
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        if let Err(e) = nmount_ro(dev, &dir) {
            let _ = fs::remove_dir(&dir);
            return Err(e);
        }
        Ok(dir)
    }
    fn unmount(&self, dir: &Path) {
        unmount_dir(dir);
        let _ = fs::remove_dir(dir);
    }
    fn own_volumes(&self) -> Vec<[u8; 16]> {
        ["/", "/home", "/var"]
            .iter()
            .filter_map(|p| atrium_volumes::ffi::tessera_group_info(Path::new(p)).ok())
            .map(|i| i.volume_uuid)
            .collect()
    }
}

#[cfg(target_os = "freebsd")]
fn nmount_ro(dev: &Path, dir: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = |b: &[u8]| CString::new(b).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL));
    let kv = [
        (c(b"fstype")?, c(b"tessera")?),
        (c(b"fspath")?, c(dir.as_os_str().as_bytes())?),
        (c(b"from")?, c(dev.as_os_str().as_bytes())?),
    ];
    let mut iov: Vec<libc::iovec> = Vec::new();
    for (k, v) in &kv {
        iov.push(libc::iovec { iov_base: k.as_ptr() as *mut _, iov_len: k.as_bytes_with_nul().len() });
        iov.push(libc::iovec { iov_base: v.as_ptr() as *mut _, iov_len: v.as_bytes_with_nul().len() });
    }
    // SAFETY: every iovec points into a CString in `kv`, alive for the call.
    let r = unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, libc::MNT_RDONLY | libc::MNT_NOSUID | libc::MNT_NOEXEC) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
fn nmount_ro(_dev: &Path, _dir: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

#[cfg(target_os = "freebsd")]
fn unmount_dir(dir: &Path) {
    use std::os::unix::ffi::OsStrExt;
    if let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) {
        // SAFETY: `c` is a valid NUL-terminated path for the call.
        unsafe { libc::unmount(c.as_ptr(), libc::MNT_FORCE) };
    }
}

#[cfg(not(target_os = "freebsd"))]
fn unmount_dir(_dir: &Path) {}

/// `--restore-begin`: prints `RESTORE_BEGUN user=<u> personas=<a,b>`.
pub fn run_restore_begin_cli(
    dev: &Path,
    recovery_file: &Path,
    oobe_file: &Path,
    ops: &dyn RestoreOps,
    arca: &dyn RestoreArca,
) -> Result<Begun, String> {
    let cfg = read_oobe_pending(oobe_file).map_err(|e| format!("read oobe-pending {}: {e}", oobe_file.display()))?;
    let code = SecretString(read_secret_file(recovery_file, MAX_RECOVERY_FILE_BYTES, true)?);
    let b = begin_restore(dev, code.as_str().trim(), &cfg.username, ops, arca)?;
    println!("RESTORE_BEGUN user={} personas={} skipped={} store={}", b.user, b.personas.join(","), b.skipped,
        b.store.as_ref().map(|(made, locked)| format!("{made}{}", if locked.is_empty() { String::new() } else { format!(" locked={}", locked.join(",")) })).unwrap_or_else(|| "none".into()));
    if b.store.is_none() {
        eprintln!("atrium-oobe: the disk has no copy of {}'s passwords and keys: the account starts with none", b.user);
    }
    if b.skipped > 0 {
        eprintln!("atrium-oobe: {} key files on the disk didn't open with this recovery key: another person's, or damaged", b.skipped);
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn sb(slots: &[u8]) -> Vec<u8> {
        let mut s = vec![0u8; 2 * SECTOR];
        s[..8].copy_from_slice(MAGIC);
        s[OFF_FEATURES..OFF_FEATURES + 4].copy_from_slice(&FEATURE_BACKUP.to_le_bytes());
        s[OFF_INCOMPAT..OFF_INCOMPAT + 4].copy_from_slice(&INCOMPAT_SEALED.to_le_bytes());
        s[OFF_UUID..OFF_UUID + 16].copy_from_slice(&[0xD1; 16]);
        s[OFF_KEY_ID..OFF_KEY_ID + 16].copy_from_slice(&[0xE1; 16]);
        for (i, t) in slots.iter().enumerate() {
            s[OFF_SLOTS + i * SLOT_LEN] = *t;
            s[OFF_SLOTS + i * SLOT_LEN + 1] = i as u8;
        }
        s
    }

    #[test]
    fn the_header_gives_the_recovery_key_slots_only() {
        let h = disk_header(&sb(&[3, 4, 0, 4])).unwrap();
        assert_eq!((h.uuid, h.key_id), ([0xD1; 16], [0xE1; 16]));
        assert_eq!(h.slots.len(), 2);
        assert_eq!((h.slots[0][1], h.slots[1][1]), (1, 3));
        assert!(disk_header(&sb(&[3])).unwrap_err().contains("only on the computer that made it"));
        let mut plain = sb(&[4]);
        plain[OFF_INCOMPAT] = 0;
        assert!(disk_header(&plain).unwrap_err().contains("not an Atrium backup disk"));
        let mut stick = sb(&[4]);
        stick[OFF_FEATURES] = 0;
        assert!(disk_header(&stick).is_err(), "a sealed stick is not a backup disk");
        assert!(disk_header(&[0u8; 100]).is_err());
        // The newer generation wins, as the kernel picks.
        let mut two = sb(&[4]);
        two[SECTOR..].copy_from_slice(&sb(&[4, 4])[..SECTOR]);
        two[SECTOR + OFF_GENERATION] = 9;
        assert_eq!(disk_header(&two).unwrap().slots.len(), 2);
        two[OFF_GENERATION] = 10;
        assert_eq!(disk_header(&two).unwrap().slots.len(), 1);
        // Copy A torn: copy B serves.
        let mut torn = sb(&[4]);
        torn[0] = 0;
        let b = sb(&[4]);
        torn[SECTOR..].copy_from_slice(&b[..SECTOR]);
        assert_eq!(disk_header(&torn).unwrap().slots.len(), 1);
    }

    #[test]
    fn passwd_with_another_person_refuses() {
        let base = "root:*:0:0::0:0:Charlie &:/root:/bin/sh\nnobody:*:65534:65534::0:0:x:/:/usr/sbin/nologin\n";
        assert!(passwd_allows_restore(base, "alice").is_ok());
        assert!(passwd_allows_restore(&format!("{base}alice:*:1001:1001::0:0::/home/alice:/bin/sh\n"), "alice").is_ok());
        assert!(passwd_allows_restore(&format!("{base}bob:*:1002:1002::0:0::/home/bob:/bin/sh\n"), "alice").is_err());
        assert!(passwd_allows_restore("garbage\n", "alice").is_err());
        // A real image's: services, app uids and nobody are no one's account.
        let image = format!("{base}_arca:*:65020:65020::0:0:Arca:/nonexistent:/usr/sbin/nologin\n_horreum:*:65064:65064::0:0::/nonexistent:/usr/sbin/nologin\natrium-app-50001:*:50001:50001::0:0::/nonexistent:/usr/sbin/nologin\n");
        assert!(passwd_allows_restore(&image, "alice").is_ok());
        assert!(passwd_allows_restore(&format!("{image}carol:*:49999:49999::0:0::/home/carol:/bin/sh\n"), "alice").is_err());
    }

    #[test]
    fn envelope_names_are_group_ids_only() {
        assert_eq!(envelope_group("7.key"), Some(7));
        assert_eq!(envelope_group("72057594037927935.key"), Some(72057594037927935));
        for n in ["0.key", "07.key", ".7.key.abcd", "7.key.tmp", "x.key", ".key", "-1.key", "99999999999999999999999.key"] {
            assert_eq!(envelope_group(n), None, "{n}");
        }
    }

    struct Ops {
        passwd: String,
        sectors: Vec<u8>,
        root: PathBuf,
        mounted: RefCell<u32>,
    }
    impl RestoreOps for Ops {
        fn read_sectors(&self, _dev: &Path) -> io::Result<Vec<u8>> { Ok(self.sectors.clone()) }
        fn passwd(&self) -> io::Result<String> { Ok(self.passwd.clone()) }
        fn mount_ro(&self, _dev: &Path) -> io::Result<PathBuf> {
            *self.mounted.borrow_mut() += 1;
            Ok(self.root.clone())
        }
        fn unmount(&self, _dir: &Path) { *self.mounted.borrow_mut() -= 1; }
        fn owner(&self) -> u32 {
            // SAFETY: getuid has no preconditions.
            unsafe { libc::getuid() }
        }
    }

    #[derive(Default)]
    struct Arca {
        begun: RefCell<bool>,
        ended: RefCell<u32>,
        wrong_key: bool,
        /// group -> (user, persona), or None: sealed to another key.
        owners: Vec<(u64, Option<(&'static str, &'static str)>)>,
    }
    impl RestoreArca for Arca {
        fn begin(&self, _r: &[u8; 32], h: &DiskHeader) -> Result<(), ClientError> {
            assert_eq!(h.slots.len(), 1);
            if self.wrong_key {
                return Err(ClientError::Refused(status::WRONG_ROOT));
            }
            *self.begun.borrow_mut() = true;
            Ok(())
        }
        fn envelope(&self, disk: &[u8; 16], group: u64, bytes: &[u8]) -> Result<(String, String), ClientError> {
            assert!(*self.begun.borrow());
            assert_eq!(disk, &[0xD1; 16]);
            assert_eq!(bytes, format!("env{group}").as_bytes());
            match self.owners.iter().find(|(g, _)| *g == group).and_then(|(_, o)| *o) {
                Some((u, p)) => Ok((u.into(), p.into())),
                None => Err(ClientError::Refused(status::WRONG_ROOT)),
            }
        }
        fn end(&self) -> Result<(), ClientError> {
            *self.ended.borrow_mut() += 1;
            Ok(())
        }
        fn store(&self, blob: &[u8]) -> Result<(u64, Vec<String>), ClientError> {
            if blob == b"bad" {
                return Err(ClientError::Refused(status::WRONG_ROOT));
            }
            assert_eq!(blob, b"alice's store");
            Ok((5, vec!["work".into()]))
        }
    }

    fn disk(groups: &[u64]) -> (tempfile::TempDir, Ops) {
        let d = tempfile::tempdir().unwrap();
        let h = d.path().join(".horreum");
        fs::create_dir(&h).unwrap();
        for g in groups {
            fs::write(h.join(format!("{g}.key")), format!("env{g}")).unwrap();
        }
        fs::write(h.join(".9.key.0011"), b"half-written").unwrap();
        let ops = Ops { passwd: "root:*:0:0::0:0::/root:/bin/sh\n".into(), sectors: sb(&[4]), root: d.path().into(), mounted: RefCell::new(0) };
        (d, ops)
    }

    fn code() -> String {
        ostiarius::recovery::RecoverySecret::generate().unwrap().encode_code().as_str().to_string()
    }

    #[test]
    fn a_restore_begins_with_the_persons_keys_and_skips_others() {
        let (_d, ops) = disk(&[7, 8, 9]);
        let arca = Arca { owners: vec![(7, Some(("alice", "personal"))), (8, None), (9, Some(("alice", "work")))], ..Default::default() };
        let b = begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).unwrap();
        assert_eq!(b, Begun { user: "alice".into(), personas: vec!["personal".into(), "work".into()], skipped: 1, store: None });
        assert_eq!(*ops.mounted.borrow(), 0, "unmounted again");
        assert_eq!(*arca.ended.borrow(), 0, "held for the account's V_CREATE");
    }

    #[test]
    fn the_persons_store_copy_goes_to_arcad_and_a_bad_one_ends_the_restore() {
        use std::os::unix::fs::PermissionsExt;
        let (d, ops) = disk(&[7]);
        let a = d.path().join(".horreum/arca");
        fs::create_dir(&a).unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(a.join("alice.store"), b"alice's store").unwrap();
        fs::write(a.join("bob.store"), b"bad").unwrap();
        let arca = Arca { owners: vec![(7, Some(("alice", "personal")))], ..Default::default() };
        let b = begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).unwrap();
        assert_eq!(b.store, Some((5, vec!["work".to_string()])));
        assert_eq!(*ops.mounted.borrow(), 0);
        // A copy arcad refuses ends the restore, the disk unmounted.
        fs::write(a.join("alice.store"), b"bad").unwrap();
        assert!(begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).unwrap_err().contains("passwords and keys"));
        assert_eq!((*arca.ended.borrow(), *ops.mounted.borrow()), (1, 0));
        // A folder others can read is not trusted.
        fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_store_copy(d.path(), ops.owner(), "alice").is_err());
        // A link in the file's place is refused.
        fs::set_permissions(&a, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(a.join("alice.store")).unwrap();
        std::os::unix::fs::symlink(a.join("bob.store"), a.join("alice.store")).unwrap();
        assert!(read_store_copy(d.path(), ops.owner(), "alice").is_err());
    }

    #[test]
    fn a_restore_for_someone_else_or_with_the_wrong_key_ends() {
        let (_d, ops) = disk(&[7]);
        let arca = Arca { owners: vec![(7, Some(("bob", "personal")))], ..Default::default() };
        assert!(begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).unwrap_err().contains("bob's"));
        assert_eq!(*arca.ended.borrow(), 1);
        let arca = Arca { owners: vec![(7, None)], ..Default::default() };
        assert!(begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).unwrap_err().contains("damaged"));
        assert_eq!(*arca.ended.borrow(), 1);
        let arca = Arca { wrong_key: true, ..Default::default() };
        assert!(begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).unwrap_err().contains("not one this disk"));
        assert_eq!(*arca.ended.borrow(), 0, "nothing begun");
        assert!(begin_restore(Path::new("/dev/da0"), "not a code", "alice", &ops, &Arca::default()).is_err());
    }

    #[test]
    fn this_computers_own_disk_is_never_restored_from() {
        struct Own(Ops);
        impl RestoreOps for Own {
            fn read_sectors(&self, d: &Path) -> io::Result<Vec<u8>> { self.0.read_sectors(d) }
            fn passwd(&self) -> io::Result<String> { self.0.passwd() }
            fn mount_ro(&self, d: &Path) -> io::Result<PathBuf> { self.0.mount_ro(d) }
            fn unmount(&self, d: &Path) { self.0.unmount(d) }
            fn own_volumes(&self) -> Vec<[u8; 16]> { vec![[0xD1; 16]] }
        }
        let (_d, ops) = disk(&[7]);
        let arca = Arca::default();
        assert!(begin_restore(Path::new("/dev/da0"), &code(), "alice", &Own(ops), &arca).unwrap_err().contains("own disk"));
        assert!(!*arca.begun.borrow());
    }

    #[test]
    fn a_machine_with_another_account_never_begins() {
        let (_d, mut ops) = disk(&[7]);
        ops.passwd.push_str("bob:*:1002:1002::0:0::/home/bob:/bin/sh\n");
        let arca = Arca::default();
        assert!(begin_restore(Path::new("/dev/da0"), &code(), "alice", &ops, &arca).is_err());
        assert!(!*arca.begun.borrow());
    }
}
