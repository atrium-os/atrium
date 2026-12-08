//! Native Tessera FDE integration for A/B updates (`docs/spec/tessera-fde.md`).
//!
//! - Detects active FDE (`kern.tessera.fde_active == 1` or `/boot/fde.hdr`),
//!   refusing `--kexec` even on Tier N because `loader_lua.efi` performs FDE
//!   unsealing and kernel key-buffer handoff on cold boot.
//! - Wraps `TKEY_FORMAT_FDE_SLOT` (`/dev/tesserakeys`) to format an inactive A/B
//!   root slot using the kernel-held FDE master key without exporting it.
//! - Updates `/boot/fde.hdr` + `/boot/fde.hwm` (and bumps TPM NV `0x01800041` on
//!   `commit-ab`) via `arcad` (`FDE_UPDATE_HDR_MAC`), atomically with `.bak`.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

use atrium_fde::{write_boot_file_atomic_with_bak, ArcaFdeClient};
use atrium_tpm::fde::{FdeHwm, FDE_HDR_SIZE, FDE_HWM_SIZE};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

pub const TESSERA_FDE_ROLE_ROOT: u8 = 1;
pub const TESSERA_FDE_ROLE_ROOT_A: u8 = 2;
pub const TESSERA_FDE_ROLE_ROOT_B: u8 = 3;
pub const TESSERA_FDE_ROLE_DATA: u8 = 4;

/// Matches `struct tkey_fde_format_slot` (`atrium-tessera/core/include/tessera/keyring.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TkeyFdeFormatSlot {
    pub role: u8,
    pub pad: [u8; 3],
    pub suite: u32,
    pub hash_alg: u32,
    pub fd: i32,
    pub uuid: [u8; 16],
    pub key_id: [u8; 16],
    pub total_sectors: u64,
    pub journal_sectors: u64,
    pub high_water: u64,
}

const _: () = {
    assert!(std::mem::size_of::<TkeyFdeFormatSlot>() == 72);
    assert!(std::mem::align_of::<TkeyFdeFormatSlot>() == 8);
};

#[cfg(target_os = "freebsd")]
const IOC_OUT: u64 = 0x4000_0000;
#[cfg(target_os = "freebsd")]
const IOC_IN: u64 = 0x8000_0000;
#[cfg(target_os = "freebsd")]
const IOC_INOUT: u64 = IOC_IN | IOC_OUT;
#[cfg(target_os = "freebsd")]
const IOCPARM_MASK: u64 = 0x1fff;

#[cfg(target_os = "freebsd")]
const fn fbsd_ioc(inout: u64, group: u8, num: u8, len: usize) -> libc::c_ulong {
    (inout | (((len as u64) & IOCPARM_MASK) << 16) | ((group as u64) << 8) | (num as u64))
        as libc::c_ulong
}

#[cfg(target_os = "freebsd")]
const TKEY_FORMAT_FDE_SLOT: libc::c_ulong =
    fbsd_ioc(IOC_INOUT, b'K', 7, std::mem::size_of::<TkeyFdeFormatSlot>());

/// Format an inactive FDE slot partition via `/dev/tesserakeys` `TKEY_FORMAT_FDE_SLOT`.
pub fn format_fde_slot_via_keyring(req: &mut TkeyFdeFormatSlot) -> io::Result<()> {
    #[cfg(target_os = "freebsd")]
    {
        use std::os::fd::AsRawFd;
        let kfd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC)
            .open("/dev/tesserakeys")?;
        // SAFETY: `kfd` is `/dev/tesserakeys` open rw/ro and `req` points to a
        // valid stack/caller `TkeyFdeFormatSlot` matching `_IOWR('K', 7, 72)`.
        let rc = unsafe { libc::ioctl(kfd.as_raw_fd(), TKEY_FORMAT_FDE_SLOT, req as *mut _) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let _ = req;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TKEY_FORMAT_FDE_SLOT is only supported on FreeBSD",
        ))
    }
}

/// Read `kern.tessera.fde_active == 1` on FreeBSD (`false` on other hosts).
pub fn kernel_fde_active() -> bool {
    #[cfg(target_os = "freebsd")]
    {
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: static NUL-terminated sysctl name and valid output buffer `(val, len)`.
        let rc = unsafe {
            libc::sysctlbyname(
                b"kern.tessera.fde_active\0".as_ptr().cast(),
                (&mut val as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        rc == 0 && val == 1
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        false
    }
}

/// Fail-closed check for active Tessera FDE (either live kernel sysctl or `fde.hdr` present).
pub fn is_fde_active(boot_dir: &Path) -> bool {
    kernel_fde_active() || boot_dir.join("fde.hdr").is_file()
}

/// Backend interface for `FDE_UPDATE_HDR_MAC` (test-injectable).
pub trait FdeUpdateBackend {
    fn update_hdr_mac(
        &self,
        hdr_raw: &[u8],
        nv_counter: u64,
        gen_root: u64,
        gen_root_a: u64,
        gen_root_b: u64,
        gen_data: u64,
        bump_tpm_nv: bool,
    ) -> io::Result<(Vec<u8>, Vec<u8>)>;
}

/// Production backend connecting to `arcad` over `ArcaFdeClient::connect_default()`.
pub struct RealFdeUpdateBackend;

impl FdeUpdateBackend for RealFdeUpdateBackend {
    fn update_hdr_mac(
        &self,
        hdr_raw: &[u8],
        nv_counter: u64,
        gen_root: u64,
        gen_root_a: u64,
        gen_root_b: u64,
        gen_data: u64,
        bump_tpm_nv: bool,
    ) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let mut client = ArcaFdeClient::connect_default()?;
        client.update_hdr_mac(
            hdr_raw,
            nv_counter,
            gen_root,
            gen_root_a,
            gen_root_b,
            gen_data,
            bump_tpm_nv,
        )
    }
}

fn read_exact_bounded(path: &Path, expected: usize, label: &str) -> io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let f = opts.open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} is not a regular file"),
        ));
    }
    let mut buf = Vec::with_capacity(expected);
    f.take((expected as u64).saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} length {} != expected {expected}", buf.len()),
        ));
    }
    Ok(buf)
}

/// Re-authenticate `/boot/fde.hdr` + `/boot/fde.hwm` via `arcad` (optionally bumping
/// `nv_counter` and TPM NV index `0x01800041` on `commit-ab`) and write both atomically
/// with `.bak` copies inside the caller's active `BootRwGuard`.
pub fn refresh_fde_boot_metadata(
    boot_dir: &Path,
    bump_tpm_nv: bool,
    backend: &dyn FdeUpdateBackend,
) -> io::Result<u64> {
    let hdr_path = boot_dir.join("fde.hdr");
    let hwm_path = boot_dir.join("fde.hwm");
    let hdr_raw = read_exact_bounded(&hdr_path, FDE_HDR_SIZE, "fde.hdr")?;
    let hwm_raw = read_exact_bounded(&hwm_path, FDE_HWM_SIZE, "fde.hwm")?;
    let cur_hwm = FdeHwm::decode_unverified(&hwm_raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("decode fde.hwm: {e}")))?;

    let next_nv = if bump_tpm_nv {
        cur_hwm
            .nv_counter
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "nv_counter overflow"))?
    } else {
        cur_hwm.nv_counter
    };

    let (new_hdr, new_hwm) = backend.update_hdr_mac(
        &hdr_raw,
        next_nv,
        cur_hwm.gen_root,
        cur_hwm.gen_root_a,
        cur_hwm.gen_root_b,
        cur_hwm.gen_data,
        bump_tpm_nv,
    )?;

    if new_hdr.len() != FDE_HDR_SIZE || new_hwm.len() != FDE_HWM_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "arcad returned invalid FDE metadata length",
        ));
    }

    write_boot_file_atomic_with_bak(boot_dir, "fde.hdr", &new_hdr, 0o600)?;
    write_boot_file_atomic_with_bak(boot_dir, "fde.hwm", &new_hwm, 0o600)?;
    let _ = fs::metadata(&hdr_path);
    Ok(next_nv)
}

/// Format an inactive A/B sealed Tessera root partition using the kernel-held
/// FDE master key (`TKEY_FORMAT_FDE_SLOT`) and refresh `/boot/fde.{hdr,hwm}`
/// without bumping the monotonic TPM NV counter (`bump_tpm_nv = false`).
#[allow(clippy::too_many_arguments)]
pub fn format_inactive_sealed_slot(
    boot_dir: &Path,
    role: u8,
    target_dev: &Path,
    uuid: [u8; 16],
    key_id: [u8; 16],
    total_sectors: u64,
    journal_sectors: u64,
    high_water: u64,
    backend: &dyn FdeUpdateBackend,
) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let dev = opts.open(target_dev)?;
    let mut req = TkeyFdeFormatSlot {
        role,
        pad: [0; 3],
        suite: 0,
        hash_alg: 0,
        fd: dev.as_raw_fd(),
        uuid,
        key_id,
        total_sectors,
        journal_sectors,
        high_water,
    };
    format_fde_slot_via_keyring(&mut req)?;
    drop(dev);
    refresh_fde_boot_metadata(boot_dir, false, backend)
}
