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
use atrium_tpm::fde::{
    FdeHeader, FdeHwm, FdeVolumeEntry, FDE_HDR_SIZE, FDE_HWM_SIZE, FDE_MAX_VOLS,
};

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
            .write(true)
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

/// Re-authenticate `hdr_raw` and `/boot/fde.hwm` via `arcad` (optionally bumping
/// `nv_counter` and TPM NV index `0x01800041` on `commit-ab`) and write both atomically
/// with `.bak` copies inside the caller's active `BootRwGuard`.
pub fn refresh_fde_boot_metadata_with_hdr(
    boot_dir: &Path,
    hdr_raw: &[u8],
    bump_tpm_nv: bool,
    backend: &dyn FdeUpdateBackend,
) -> io::Result<u64> {
    if hdr_raw.len() != FDE_HDR_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("fde.hdr length {} != expected {FDE_HDR_SIZE}", hdr_raw.len()),
        ));
    }
    let hdr_path = boot_dir.join("fde.hdr");
    let hwm_path = boot_dir.join("fde.hwm");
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
        hdr_raw,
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

/// Re-authenticate existing `/boot/fde.hdr` + `/boot/fde.hwm` via `arcad`
/// (optionally bumping `nv_counter` and TPM NV index `0x01800041` on `commit-ab`)
/// and write both atomically with `.bak` copies inside the caller's active `BootRwGuard`.
pub fn refresh_fde_boot_metadata(
    boot_dir: &Path,
    bump_tpm_nv: bool,
    backend: &dyn FdeUpdateBackend,
) -> io::Result<u64> {
    let hdr_raw = read_exact_bounded(&boot_dir.join("fde.hdr"), FDE_HDR_SIZE, "fde.hdr")?;
    refresh_fde_boot_metadata_with_hdr(boot_dir, &hdr_raw, bump_tpm_nv, backend)
}

/// Upsert `entry` into a decoded [`FdeHeader`], replacing an existing entry with the
/// same `role` in place or appending when fewer than `FDE_MAX_VOLS` entries exist.
pub fn upsert_fde_volume_entry(hdr: &mut FdeHeader, entry: FdeVolumeEntry) -> io::Result<()> {
    if let Some(slot) = hdr.vols.iter_mut().find(|v| v.role == entry.role) {
        *slot = entry;
        return Ok(());
    }
    if hdr.vols.len() >= FDE_MAX_VOLS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "fde.hdr volume table is full",
        ));
    }
    hdr.vols.push(entry);
    Ok(())
}

/// Prepare `updated_hdr` bytes by upserting `entry` into `boot_dir/fde.hdr`.
pub fn prepare_fde_hdr_with_slot(
    boot_dir: &Path,
    role: u8,
    gpt_label: &str,
    uuid: [u8; 16],
    key_id: [u8; 16],
) -> io::Result<[u8; FDE_HDR_SIZE]> {
    let entry = FdeVolumeEntry::set_label(role, uuid, key_id, gpt_label)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("volume entry: {e}")))?;
    let hdr_raw = read_exact_bounded(&boot_dir.join("fde.hdr"), FDE_HDR_SIZE, "fde.hdr")?;
    let mut hdr = FdeHeader::decode(&hdr_raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("decode fde.hdr: {e}")))?;
    upsert_fde_volume_entry(&mut hdr, entry)?;
    hdr.encode_unauthenticated().map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidData, format!("encode updated fde.hdr: {e}"))
    })
}

/// Format an inactive FDE slot partition via `TKEY_FORMAT_FDE_SLOT` without
/// touching `boot_dir` or `arcad` (caller uses this when root cannot call `arcad`
/// directly and invokes `update_fde_slot_hdr` under the `atrium-liveupd` service uid).
#[allow(clippy::too_many_arguments)]
pub fn format_slot_device_only(
    role: u8,
    target_dev: &Path,
    uuid: [u8; 16],
    key_id: [u8; 16],
    total_sectors: u64,
    journal_sectors: u64,
    high_water: u64,
    hash_alg: u32,
) -> io::Result<()> {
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
        hash_alg,
        fd: dev.as_raw_fd(),
        uuid,
        key_id,
        total_sectors,
        journal_sectors,
        high_water,
    };
    format_fde_slot_via_keyring(&mut req)
}

/// Upsert a formatted slot's volume entry into `boot_dir/fde.hdr` and
/// re-authenticate `fde.{hdr,hwm}` via `arcad` (`FDE_UPDATE_HDR_MAC`, `bump_tpm_nv = false`).
pub fn update_fde_slot_hdr(
    boot_dir: &Path,
    role: u8,
    gpt_label: &str,
    uuid: [u8; 16],
    key_id: [u8; 16],
    backend: &dyn FdeUpdateBackend,
) -> io::Result<u64> {
    let updated_hdr = prepare_fde_hdr_with_slot(boot_dir, role, gpt_label, uuid, key_id)?;
    refresh_fde_boot_metadata_with_hdr(boot_dir, &updated_hdr, false, backend)
}

/// Format an inactive A/B sealed Tessera partition using the kernel-held
/// FDE master key (`TKEY_FORMAT_FDE_SLOT`), upsert its volume entry into `fde.hdr`,
/// and refresh `/boot/fde.{hdr,hwm}` via `arcad` without bumping TPM NV (`bump_tpm_nv = false`).
#[allow(clippy::too_many_arguments)]
pub fn format_inactive_sealed_slot(
    boot_dir: &Path,
    role: u8,
    target_dev: &Path,
    gpt_label: &str,
    uuid: [u8; 16],
    key_id: [u8; 16],
    total_sectors: u64,
    journal_sectors: u64,
    high_water: u64,
    hash_alg: u32,
    backend: &dyn FdeUpdateBackend,
) -> io::Result<u64> {
    let updated_hdr = prepare_fde_hdr_with_slot(boot_dir, role, gpt_label, uuid, key_id)?;
    format_slot_device_only(
        role,
        target_dev,
        uuid,
        key_id,
        total_sectors,
        journal_sectors,
        high_water,
        hash_alg,
    )?;
    refresh_fde_boot_metadata_with_hdr(boot_dir, &updated_hdr, false, backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_tpm::fde::{
        derive_fde_subkeys, seal_passphrase_or_recovery_slot, FDE_ARGON2_MEM_KIB, FDE_ARGON2_TIME,
        FDE_HDR_VERSION, FDE_HWM_VERSION, FDE_ROLE_DATA, FDE_ROLE_ROOT_A, FDE_ROLE_ROOT_B,
        FDE_SLOT_RECOVERY, FDE_SUITE_XCHACHA20_POLY,
    };
    use tempfile::TempDir;

    struct TestArcaBackend([u8; 32]);

    impl FdeUpdateBackend for TestArcaBackend {
        fn update_hdr_mac(
            &self,
            hdr_raw: &[u8],
            nv_counter: u64,
            gen_root: u64,
            gen_root_a: u64,
            gen_root_b: u64,
            gen_data: u64,
            _bump_tpm_nv: bool,
        ) -> io::Result<(Vec<u8>, Vec<u8>)> {
            let mut hdr = FdeHeader::decode(hdr_raw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
            let new_hdr = hdr
                .seal_and_encode(&self.0)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
            let (k_hdr, _, _) = derive_fde_subkeys(&self.0, &hdr.fde_key_id);
            let mut hwm = FdeHwm {
                version: FDE_HWM_VERSION,
                fde_key_id: hdr.fde_key_id,
                nv_counter,
                gen_root,
                gen_root_a,
                gen_root_b,
                gen_data,
                hwm_mac: [0; 32],
            };
            let new_hwm = hwm.seal_and_encode(&k_hdr);
            Ok((new_hdr.to_vec(), new_hwm.to_vec()))
        }
    }

    #[test]
    fn upsert_fde_volume_entry_inserts_and_replaces_role_with_valid_re_mac() {
        let mk = [0x5Au8; 32];
        let fde_kid = [0x11u8; 16];
        let rec_slot = seal_passphrase_or_recovery_slot(
            FDE_SLOT_RECOVERY,
            &fde_kid,
            &[0x22u8; 16],
            &mk,
            FDE_ARGON2_MEM_KIB,
            FDE_ARGON2_TIME,
        )
        .unwrap();
        let mut hdr = FdeHeader {
            version: FDE_HDR_VERSION,
            flags: 0,
            fde_key_id: fde_kid,
            fde_check: [0; 32],
            tpm_nv_index: 0,
            enc_suite: FDE_SUITE_XCHACHA20_POLY,
            srk_pub_x: [0; 32],
            srk_pub_y: [0; 32],
            vols: vec![
                FdeVolumeEntry::set_label(FDE_ROLE_ROOT_A, [0xA1; 16], [0xB1; 16], "atrium-root-a")
                    .unwrap(),
                FdeVolumeEntry::set_label(FDE_ROLE_DATA, [0xD1; 16], [0xE1; 16], "atrium-data")
                    .unwrap(),
            ],
            slots: vec![rec_slot],
            hdr_mac: [0; 32],
        };
        let hdr_raw = hdr.seal_and_encode(&mk).unwrap();
        let (k_hdr, _, _) = derive_fde_subkeys(&mk, &fde_kid);
        let mut hwm = FdeHwm {
            version: FDE_HWM_VERSION,
            fde_key_id: fde_kid,
            nv_counter: 1,
            gen_root: 0,
            gen_root_a: 0,
            gen_root_b: 0,
            gen_data: 0,
            hwm_mac: [0; 32],
        };
        let hwm_raw = hwm.seal_and_encode(&k_hdr);

        let dir = TempDir::new().unwrap();
        write_boot_file_atomic_with_bak(dir.path(), "fde.hdr", &hdr_raw, 0o600).unwrap();
        write_boot_file_atomic_with_bak(dir.path(), "fde.hwm", &hwm_raw, 0o600).unwrap();

        let backend = TestArcaBackend(mk);
        let mut decoded = FdeHeader::decode(&fs::read(dir.path().join("fde.hdr")).unwrap()).unwrap();
        let root_b = FdeVolumeEntry::set_label(
            FDE_ROLE_ROOT_B,
            [0xB2; 16],
            [0xC2; 16],
            "atrium-root-b-1234",
        )
        .unwrap();
        upsert_fde_volume_entry(&mut decoded, root_b).unwrap();
        let encoded_insert = decoded.encode_unauthenticated().unwrap();
        let nv = refresh_fde_boot_metadata_with_hdr(dir.path(), &encoded_insert, false, &backend)
            .unwrap();
        assert_eq!(nv, 1);

        let after_insert_bytes = fs::read(dir.path().join("fde.hdr")).unwrap();
        let after_insert = FdeHeader::decode(&after_insert_bytes).unwrap();
        assert_eq!(after_insert.vols.len(), 3);
        assert_eq!(after_insert.vols[2].role, FDE_ROLE_ROOT_B);
        assert_eq!(after_insert.vols[2].uuid, [0xB2; 16]);
        assert_eq!(after_insert.vols[2].key_id, [0xC2; 16]);
        assert_eq!(after_insert.vols[2].label_str(), "atrium-root-b-1234");
        assert!(after_insert.verify_mac(&after_insert_bytes, &mk).is_ok());

        // Second upsert for ROOT_B replaces in place (still 3 entries, updated uuid/key_id).
        let mut decoded2 = after_insert;
        let root_b2 = FdeVolumeEntry::set_label(
            FDE_ROLE_ROOT_B,
            [0xB3; 16],
            [0xC3; 16],
            "atrium-root-b-1234",
        )
        .unwrap();
        upsert_fde_volume_entry(&mut decoded2, root_b2).unwrap();
        let encoded_replace = decoded2.encode_unauthenticated().unwrap();
        refresh_fde_boot_metadata_with_hdr(dir.path(), &encoded_replace, false, &backend).unwrap();
        let after_replace_bytes = fs::read(dir.path().join("fde.hdr")).unwrap();
        let after_replace = FdeHeader::decode(&after_replace_bytes).unwrap();
        assert_eq!(after_replace.vols.len(), 3);
        assert_eq!(after_replace.vols[2].uuid, [0xB3; 16]);
        assert_eq!(after_replace.vols[2].key_id, [0xC3; 16]);
        assert!(after_replace.verify_mac(&after_replace_bytes, &mk).is_ok());
    }
}
