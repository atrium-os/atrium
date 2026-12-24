//! Tessera volume keys (tessera-encryption.md §4.3): the kernel keyring.
//!
//! A `VolumeKey` item is used by the kernel and by nobody else. arcad opens
//! `/dev/tesserakeys` at start and is the only process that loads keys into
//! it; the key goes from the store's locked memory into the ioctl buffer and
//! is wiped there. No op returns it.
//!
//! The item: scope `key_id[16] | volume uuid[16] | group u64 LE`, value
//! `key[32] | high_water u64 LE`, account = the label Scrinium and Curia show.

use std::io;

/// The recipient every volume key is stored for. It is not a caller: the
/// volume ops look items up under it on behalf of [`SERVICES`], and no
/// service may take this name (`label::parse_services` drops it).
pub const RECIPIENT: &str = "tessera-keyring";

/// The services that may use the volume ops: dispensatord for sticks,
/// atrium-volumes (run by portcullisd at login) for key groups.
pub const SERVICES: [&str; 2] = ["dispensatord", "atrium-volumes"];

pub const SCOPE_LEN: usize = 40;
pub const VALUE_LEN: usize = 40;

/// What the kernel is told with a key (`struct tkey_load` minus the key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadInfo {
    pub key_id: [u8; 16],
    pub uuid: [u8; 16],
    pub group: u64,
    pub high_water: u64,
    pub owner_uid: u32,
    /// `user/persona`, cut to 31 bytes.
    pub owner_label: String,
    /// `TKEY_LOAD_OLDER_RO` (§8): the person verified opening an older
    /// copy; the key opens it below `high_water`, read-only only.
    pub older_read_only: bool,
    /// `TKEY_LOAD_RESTORED` (backup.md §15.7 step 7): a persona's group
    /// key restored from a backup disk; GROUP_ADOPT may make its group on
    /// this live volume once.
    pub restored: bool,
}

/// Returned by `TKEY_FDE_GET_ARCA_BIND` (`tessera-fde.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeBind {
    pub fde_key_id: [u8; 16],
    pub k_arca_bind: [u8; 32],
    pub flags: u32,
}

/// Returned once by `TKEY_FDE_EXPORT_ONCE`.
pub struct FdeExport {
    pub fde_key_id: [u8; 16],
    pub fde_mk: zeroize::Zeroizing<[u8; 32]>,
    pub flags: u32,
    pub enc_suite: u8,
}

/// Returned by `TKEY_FDE_STATUS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeKernelStatus {
    pub active: bool,
    pub enc_suite: u8,
    pub nvols: u8,
    pub exported: bool,
    pub flags: u32,
    pub fde_key_id: [u8; 16],
    pub mode: String,
}

/// The kernel keyring, or a stand-in for tests.
pub trait Keyring: Send {
    /// Load `key` for `info`'s scope. `Err(EEXIST)` if the id is loaded.
    fn load(&mut self, info: &LoadInfo, key: &[u8; 32]) -> Result<(), i32>;
    /// `Err(ENOENT)` if not loaded.
    fn drop_key(&mut self, key_id: &[u8; 16]) -> Result<(), i32>;
    /// The highest generation committed under the key since it was loaded.
    fn generation(&mut self, key_id: &[u8; 16]) -> Result<u64, i32>;
    /// Query `K_arca_bind` if kernel booted under Tessera FDE (`ENOENT` otherwise).
    fn fde_get_arca_bind(&mut self) -> Result<FdeBind, i32> {
        Err(libc::ENOENT)
    }
    /// Export the kernel's `fde_mk` once (`EALREADY` if already exported; `ENOENT` if no FDE).
    fn fde_export_once(&mut self) -> Result<FdeExport, i32> {
        Err(libc::ENOSYS)
    }
    /// Read current kernel FDE status (`ENOENT` if no FDE).
    fn fde_status(&mut self) -> Result<FdeKernelStatus, i32> {
        Err(libc::ENOENT)
    }
}

pub fn encode_scope(key_id: &[u8; 16], uuid: &[u8; 16], group: u64) -> [u8; SCOPE_LEN] {
    let mut s = [0u8; SCOPE_LEN];
    s[..16].copy_from_slice(key_id);
    s[16..32].copy_from_slice(uuid);
    s[32..].copy_from_slice(&group.to_le_bytes());
    s
}

/// `(key_id, uuid, group)`, or `None` for a scope that isn't a volume key's.
pub fn decode_scope(s: &[u8]) -> Option<([u8; 16], [u8; 16], u64)> {
    if s.len() != SCOPE_LEN {
        return None;
    }
    Some((s[..16].try_into().ok()?, s[16..32].try_into().ok()?, u64::from_le_bytes(s[32..].try_into().ok()?)))
}

/// A backup disk's copy of a persona's group key (backup.md §13.2): scope
/// `key_id[16] | disk uuid[16] | group u64 LE | home uuid[16]`, the value
/// the group key's own. The home uuid is the group's home volume, the key
/// uuid its blobs are sealed under. Its length keeps it apart from every
/// key that VK_LOAD and VK_FIND may load.
pub const COPY_SCOPE_LEN: usize = 56;

pub fn encode_copy_scope(key_id: &[u8; 16], disk: &[u8; 16], group: u64, home: &[u8; 16]) -> [u8; COPY_SCOPE_LEN] {
    let mut s = [0u8; COPY_SCOPE_LEN];
    s[..SCOPE_LEN].copy_from_slice(&encode_scope(key_id, disk, group));
    s[SCOPE_LEN..].copy_from_slice(home);
    s
}

/// `(key_id, disk uuid, group, home uuid)`.
pub type CopyScope = ([u8; 16], [u8; 16], u64, [u8; 16]);

/// A copy's scope, or `None` for any other scope.
pub fn decode_copy_scope(s: &[u8]) -> Option<CopyScope> {
    if s.len() != COPY_SCOPE_LEN {
        return None;
    }
    let (k, u, g) = decode_scope(&s[..SCOPE_LEN])?;
    Some((k, u, g, s[SCOPE_LEN..].try_into().ok()?))
}

/// A persona's key group key or its copy on a backup disk, as the kernel
/// is told it: `(key_id, volume uuid, group)`. The persona's lock, unlock
/// and removal treat both alike; nothing else does.
pub fn decode_group_scope(s: &[u8]) -> Option<([u8; 16], [u8; 16], u64)> {
    decode_scope(s).or_else(|| decode_copy_scope(s).map(|(k, u, g, _)| (k, u, g))).filter(|&(_, _, g)| g != 0)
}

pub fn owner_label(user: &str, persona: &str) -> String {
    let mut l = format!("{user}/{persona}");
    while l.len() > 31 {
        l.pop();
    }
    l
}

/// `/dev/tesserakeys` (atrium-tessera/core/include/tessera/keyring.h).
#[cfg(target_os = "freebsd")]
pub mod dev {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct TkeyLoad {
        key_id: [u8; 16],
        scope_uuid: [u8; 16],
        scope_group: u64,
        key: [u8; 32],
        high_water: u64,
        owner_uid: u32,
        flags: u32,
        owner_label: [u8; 32],
    }
    #[repr(C)]
    struct TkeyId {
        key_id: [u8; 16],
    }
    #[repr(C)]
    struct TkeyGen {
        key_id: [u8; 16],
        generation: u64,
    }
    const _: () = assert!(std::mem::size_of::<TkeyLoad>() == 120);
    const _: () = assert!(std::mem::size_of::<TkeyGen>() == 24);

    // _IOW('K', 1, struct tkey_load), _IOW('K', 2, struct tkey_id),
    // _IOWR('K', 3, struct tkey_gen) (sys/ioccom.h).
    const fn ioc(inout: u64, n: u64, len: usize) -> libc::c_ulong {
        (inout | ((len as u64 & 0x1fff) << 16) | ((b'K' as u64) << 8) | n) as libc::c_ulong
    }
    const IOC_OUT: u64 = 0x4000_0000;
    const IOC_IN: u64 = 0x8000_0000;
    const IOC_INOUT: u64 = 0xc000_0000;
    const TKEY_LOAD: libc::c_ulong = ioc(IOC_IN, 1, std::mem::size_of::<TkeyLoad>());
    const TKEY_DROP: libc::c_ulong = ioc(IOC_IN, 2, std::mem::size_of::<TkeyId>());
    const TKEY_GEN: libc::c_ulong = ioc(IOC_INOUT, 3, std::mem::size_of::<TkeyGen>());

    #[repr(C)]
    struct TkeyFdeBind {
        fde_key_id: [u8; 16],
        k_arca_bind: [u8; 32],
        flags: u32,
        pad: u32,
    }
    #[repr(C)]
    struct TkeyFdeExport {
        fde_key_id: [u8; 16],
        fde_mk: [u8; 32],
        flags: u32,
        enc_suite: u8,
        pad: [u8; 3],
    }
    #[repr(C)]
    struct TkeyFdeStatus {
        active: u8,
        enc_suite: u8,
        nvols: u8,
        exported: u8,
        flags: u32,
        fde_key_id: [u8; 16],
        mode: [u8; 16],
    }
    const _: () = assert!(std::mem::size_of::<TkeyFdeBind>() == 56);
    const _: () = assert!(std::mem::size_of::<TkeyFdeExport>() == 56);
    const _: () = assert!(std::mem::size_of::<TkeyFdeStatus>() == 40);
    const TKEY_FDE_GET_ARCA_BIND: libc::c_ulong = ioc(IOC_OUT, 5, std::mem::size_of::<TkeyFdeBind>());
    const TKEY_FDE_EXPORT_ONCE: libc::c_ulong = ioc(IOC_OUT, 6, std::mem::size_of::<TkeyFdeExport>());
    const TKEY_FDE_STATUS: libc::c_ulong = ioc(IOC_OUT, 8, std::mem::size_of::<TkeyFdeStatus>());

    pub const PATH: &str = "/dev/tesserakeys";

    pub struct Device(File);

    impl Device {
        /// Open the keyring for writing. Done once, before arcad serves.
        pub fn open(path: &str) -> io::Result<Device> {
            Ok(Device(std::fs::OpenOptions::new().read(true).write(true).open(path)?))
        }
        fn ioctl<T>(&self, cmd: libc::c_ulong, arg: &mut T) -> Result<(), i32> {
            // SAFETY: arg is a live, correctly sized #[repr(C)] struct that
            // matches the command's encoded length.
            let r = unsafe { libc::ioctl(self.0.as_raw_fd(), cmd, arg as *mut T) };
            if r == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    impl Keyring for Device {
        fn load(&mut self, info: &LoadInfo, key: &[u8; 32]) -> Result<(), i32> {
            let mut l = TkeyLoad {
                key_id: info.key_id,
                scope_uuid: info.uuid,
                scope_group: info.group,
                key: *key,
                high_water: info.high_water,
                owner_uid: info.owner_uid,
                flags: u32::from(info.older_read_only) | (u32::from(info.restored) << 1),
                owner_label: [0; 32],
            };
            let lb = info.owner_label.as_bytes();
            l.owner_label[..lb.len().min(31)].copy_from_slice(&lb[..lb.len().min(31)]);
            let r = self.ioctl(TKEY_LOAD, &mut l);
            for b in l.key.iter_mut() {
                // SAFETY: plain bytes; volatile so the wipe is not elided.
                unsafe { std::ptr::write_volatile(b, 0) };
            }
            r
        }
        fn drop_key(&mut self, key_id: &[u8; 16]) -> Result<(), i32> {
            self.ioctl(TKEY_DROP, &mut TkeyId { key_id: *key_id })
        }
        fn generation(&mut self, key_id: &[u8; 16]) -> Result<u64, i32> {
            let mut g = TkeyGen { key_id: *key_id, generation: 0 };
            self.ioctl(TKEY_GEN, &mut g)?;
            Ok(g.generation)
        }
        fn fde_get_arca_bind(&mut self) -> Result<FdeBind, i32> {
            let mut b = TkeyFdeBind {
                fde_key_id: [0; 16],
                k_arca_bind: [0; 32],
                flags: 0,
                pad: 0,
            };
            self.ioctl(TKEY_FDE_GET_ARCA_BIND, &mut b)?;
            let res = FdeBind {
                fde_key_id: b.fde_key_id,
                k_arca_bind: b.k_arca_bind,
                flags: b.flags,
            };
            for x in b.k_arca_bind.iter_mut() {
                // SAFETY: plain bytes; volatile wipe so kernel binding does not linger.
                unsafe { std::ptr::write_volatile(x, 0) };
            }
            Ok(res)
        }
        fn fde_export_once(&mut self) -> Result<FdeExport, i32> {
            let mut ex = TkeyFdeExport {
                fde_key_id: [0; 16],
                fde_mk: [0; 32],
                flags: 0,
                enc_suite: 0,
                pad: [0; 3],
            };
            let res = self.ioctl(TKEY_FDE_EXPORT_ONCE, &mut ex);
            let mk = zeroize::Zeroizing::new(ex.fde_mk);
            for x in ex.fde_mk.iter_mut() {
                // SAFETY: plain bytes; volatile wipe so FDE_MK leaves stack frame.
                unsafe { std::ptr::write_volatile(x, 0) };
            }
            res?;
            Ok(FdeExport {
                fde_key_id: ex.fde_key_id,
                fde_mk: mk,
                flags: ex.flags,
                enc_suite: ex.enc_suite,
            })
        }
        fn fde_status(&mut self) -> Result<FdeKernelStatus, i32> {
            let mut st = TkeyFdeStatus {
                active: 0,
                enc_suite: 0,
                nvols: 0,
                exported: 0,
                flags: 0,
                fde_key_id: [0; 16],
                mode: [0; 16],
            };
            self.ioctl(TKEY_FDE_STATUS, &mut st)?;
            let mlen = st.mode.iter().position(|&b| b == 0).unwrap_or(st.mode.len());
            Ok(FdeKernelStatus {
                active: st.active != 0,
                enc_suite: st.enc_suite,
                nvols: st.nvols,
                exported: st.exported != 0,
                flags: st.flags,
                fde_key_id: st.fde_key_id,
                mode: String::from_utf8_lossy(&st.mode[..mlen]).into_owned(),
            })
        }
    }
}

/// Optional FDE state hosted inside [`MemKeyring`] for unit tests.
#[derive(Clone)]
pub struct MemFdeState {
    pub fde_key_id: [u8; 16],
    pub fde_mk: zeroize::Zeroizing<[u8; 32]>,
    pub enc_suite: u8,
    pub nvols: u8,
    pub flags: u32,
    pub exported: bool,
    pub mode: String,
}

/// A keyring in memory, for tests: what was loaded, and generations to
/// report. Keeps the keys so a test can check they match the item.
#[derive(Default)]
pub struct MemKeyring {
    pub loaded: Vec<(LoadInfo, [u8; 32])>,
    pub generations: Vec<([u8; 16], u64)>,
    pub fde: Option<MemFdeState>,
}

impl Keyring for MemKeyring {
    fn load(&mut self, info: &LoadInfo, key: &[u8; 32]) -> Result<(), i32> {
        if self.loaded.iter().any(|(i, _)| i.key_id == info.key_id) {
            return Err(libc::EEXIST);
        }
        self.loaded.push((info.clone(), *key));
        Ok(())
    }
    fn drop_key(&mut self, key_id: &[u8; 16]) -> Result<(), i32> {
        let n = self.loaded.len();
        self.loaded.retain(|(i, _)| &i.key_id != key_id);
        if self.loaded.len() == n {
            Err(libc::ENOENT)
        } else {
            Ok(())
        }
    }
    fn generation(&mut self, key_id: &[u8; 16]) -> Result<u64, i32> {
        if !self.loaded.iter().any(|(i, _)| &i.key_id == key_id) {
            return Err(libc::ENOENT);
        }
        Ok(self.generations.iter().find(|(k, _)| k == key_id).map(|(_, g)| *g).unwrap_or(0))
    }
    fn fde_get_arca_bind(&mut self) -> Result<FdeBind, i32> {
        let fde = self.fde.as_ref().ok_or(libc::ENOENT)?;
        let (_, _, k_bind) = atrium_tpm::fde::derive_fde_subkeys(&fde.fde_mk, &fde.fde_key_id);
        Ok(FdeBind {
            fde_key_id: fde.fde_key_id,
            k_arca_bind: *k_bind,
            flags: fde.flags,
        })
    }
    fn fde_export_once(&mut self) -> Result<FdeExport, i32> {
        let fde = self.fde.as_mut().ok_or(libc::ENOENT)?;
        if fde.exported {
            return Err(libc::EALREADY);
        }
        fde.exported = true;
        Ok(FdeExport {
            fde_key_id: fde.fde_key_id,
            fde_mk: fde.fde_mk.clone(),
            flags: fde.flags,
            enc_suite: fde.enc_suite,
        })
    }
    fn fde_status(&mut self) -> Result<FdeKernelStatus, i32> {
        let fde = self.fde.as_ref().ok_or(libc::ENOENT)?;
        Ok(FdeKernelStatus {
            active: true,
            enc_suite: fde.enc_suite,
            nvols: fde.nvols,
            exported: fde.exported,
            flags: fde.flags,
            fde_key_id: fde.fde_key_id,
            mode: fde.mode.clone(),
        })
    }
}

/// Shared in tests: the state owns a boxed keyring, the test keeps a handle.
impl<K: Keyring> Keyring for std::sync::Arc<std::sync::Mutex<K>> {
    fn load(&mut self, info: &LoadInfo, key: &[u8; 32]) -> Result<(), i32> {
        self.lock().map_err(|_| libc::EIO)?.load(info, key)
    }
    fn drop_key(&mut self, key_id: &[u8; 16]) -> Result<(), i32> {
        self.lock().map_err(|_| libc::EIO)?.drop_key(key_id)
    }
    fn generation(&mut self, key_id: &[u8; 16]) -> Result<u64, i32> {
        self.lock().map_err(|_| libc::EIO)?.generation(key_id)
    }
    fn fde_get_arca_bind(&mut self) -> Result<FdeBind, i32> {
        self.lock().map_err(|_| libc::EIO)?.fde_get_arca_bind()
    }
    fn fde_export_once(&mut self) -> Result<FdeExport, i32> {
        self.lock().map_err(|_| libc::EIO)?.fde_export_once()
    }
    fn fde_status(&mut self) -> Result<FdeKernelStatus, i32> {
        self.lock().map_err(|_| libc::EIO)?.fde_status()
    }
}

#[allow(dead_code)]
fn _io(_: io::Error) {}
