//! FreeBSD `/dev/efi` runtime UEFI variable access (`sys/sys/efiio.h`).
//!
//! Used by `atrium-tpm probe`, `atrium-tpm sb-status`, and `atrium-tpm sb-enroll`
//! to read `SecureBoot`, `SetupMode`, `PK`, `KEK`, `db`, and `dbx` directly from
//! UEFI Runtime Services and write authenticated variable updates (`db` -> `KEK` -> `PK`)
//! during Setup Mode enrolment (`docs/spec/tpm-boot.md` §6.3).

use crate::error::{Result, TpmError};
use crate::secureboot::{
    SetupMode, EFI_GLOBAL_VARIABLE_GUID, EFI_IMAGE_SECURITY_DATABASE_GUID, EFI_VAR_ATTR_TIME_AUTH,
    EfiGuid, MAX_AUTH_VAR_BYTES,
};

/// Maximum EFI variable payload read or written via `/dev/efi`.
pub const MAX_EFI_VAR_BYTES: usize = MAX_AUTH_VAR_BYTES;

/// Maximum UTF-8 variable name length accepted before UTF-16LE encoding.
pub const MAX_EFI_VAR_NAME_LEN: usize = 128;

/// Live UEFI Secure Boot status read from `/dev/efi` (`EFI_GLOBAL_VARIABLE` & `EFI_IMAGE_SECURITY_DATABASE`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EfiSecureBootStatus {
    pub secure_boot: bool,
    pub setup_mode: SetupMode,
    pub pk_present: bool,
    pub kek_present: bool,
    pub db_present: bool,
    pub dbx_present: bool,
}

impl EfiSecureBootStatus {
    /// Format multi-line status output for `atrium-tpm sb-status`.
    pub fn format_text(&self) -> String {
        let sb = if self.secure_boot { "on" } else { "off" };
        let setup = match self.setup_mode {
            SetupMode::Setup => "true",
            SetupMode::User => "false",
            SetupMode::Unknown => "unknown",
        };
        format!(
            "secure_boot: {sb}\nsetup_mode: {setup}\npk_present: {}\nkek_present: {}\ndb_present: {}\ndbx_present: {}\n",
            self.pk_present, self.kek_present, self.db_present, self.dbx_present
        )
    }
}

/// Encode an ASCII UEFI variable name as NUL-terminated UTF-16LE (`Vec<u16>`)
/// and return `(utf16_units, byte_len_including_nul)`.
pub fn encode_var_name_utf16(name: &str) -> Result<(Vec<u16>, usize)> {
    if name.is_empty() || name.len() > MAX_EFI_VAR_NAME_LEN {
        return Err(TpmError::InvalidArg("invalid EFI variable name length"));
    }
    if !name.bytes().all(|b| b.is_ascii() && b != 0 && !b.is_ascii_control()) {
        return Err(TpmError::InvalidArg("EFI variable name must be printable ASCII"));
    }
    let mut units: Vec<u16> = name.bytes().map(u16::from).collect();
    units.push(0);
    let byte_len = units
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or(TpmError::BoundedLimit("EFI variable name byte length overflow"))?;
    Ok((units, byte_len))
}

#[cfg(target_os = "freebsd")]
mod freebsd {
    use std::fs::OpenOptions;
    use std::io;
    use std::os::fd::AsRawFd;

    use super::*;

    #[repr(C)]
    struct EfiVarIoctl {
        name: *mut u16,
        namesize: usize,
        vendor: [u8; 16],
        attrib: u32,
        data: *mut u8,
        datasize: usize,
    }

    const _: () = {
        assert!(std::mem::size_of::<EfiVarIoctl>() == 56);
    };

    const fn freebsd_iowr(group: u8, num: u8, len: usize) -> libc::c_ulong {
        0xC000_0000
            | (((len as libc::c_ulong) & 0x1fff) << 16)
            | ((group as libc::c_ulong) << 8)
            | (num as libc::c_ulong)
    }

    const EFIIOC_VAR_GET: libc::c_ulong =
        freebsd_iowr(b'E', 4, std::mem::size_of::<EfiVarIoctl>());
    const EFIIOC_VAR_SET: libc::c_ulong =
        freebsd_iowr(b'E', 6, std::mem::size_of::<EfiVarIoctl>());

    fn open_efi() -> Result<std::fs::File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/efi")
            .map_err(TpmError::Io)
    }

    pub fn read_efi_var(guid: EfiGuid, name: &str) -> Result<Option<Vec<u8>>> {
        let (mut name_w, namesize) = encode_var_name_utf16(name)?;
        let file = open_efi()?;

        let mut small = [0u8; 256];
        let mut req = EfiVarIoctl {
            name: name_w.as_mut_ptr(),
            namesize,
            vendor: guid.0,
            attrib: 0,
            data: small.as_mut_ptr(),
            datasize: small.len(),
        };

        // SAFETY: `req` is initialized and points to live `name_w` and `small` buffers matching `EFIIOC_VAR_GET`.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), EFIIOC_VAR_GET, &mut req) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(TpmError::Io(err));
        }

        // `efidev.c` sets `req.data = NULL` and returns `rc == 0` with `req.datasize = required` on EOVERFLOW.
        if !req.data.is_null() {
            if req.datasize > small.len() {
                return Err(TpmError::Framing("kernel returned EFI datasize larger than buffer"));
            }
            return Ok(Some(small[..req.datasize].to_vec()));
        }

        let need = req.datasize;
        if need == 0 {
            return Ok(Some(Vec::new()));
        }
        if need > MAX_EFI_VAR_BYTES {
            return Err(TpmError::BoundedLimit("EFI variable size exceeds maximum bound"));
        }

        let mut buf = vec![0u8; need];
        req.data = buf.as_mut_ptr();
        req.datasize = buf.len();
        // SAFETY: `req` points to live `name_w` and `buf` of length `need`.
        let rc2 = unsafe { libc::ioctl(file.as_raw_fd(), EFIIOC_VAR_GET, &mut req) };
        if rc2 < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(TpmError::Io(err));
        }
        if req.data.is_null() || req.datasize > buf.len() {
            return Err(TpmError::Framing("EFI variable read returned incomplete size"));
        }
        buf.truncate(req.datasize);
        Ok(Some(buf))
    }

    pub fn write_efi_var(guid: EfiGuid, name: &str, attrib: u32, data: &[u8]) -> Result<()> {
        if data.len() > MAX_EFI_VAR_BYTES {
            return Err(TpmError::BoundedLimit("EFI variable write exceeds maximum bound"));
        }
        let (mut name_w, namesize) = encode_var_name_utf16(name)?;
        let file = open_efi()?;

        let mut payload = data.to_vec();
        let data_ptr = if payload.is_empty() {
            std::ptr::null_mut()
        } else {
            payload.as_mut_ptr()
        };
        let mut req = EfiVarIoctl {
            name: name_w.as_mut_ptr(),
            namesize,
            vendor: guid.0,
            attrib,
            data: data_ptr,
            datasize: payload.len(),
        };

        // SAFETY: `req` references valid NUL-terminated UTF-16LE `name_w` and `payload` of length `datasize`.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), EFIIOC_VAR_SET, &mut req) };
        if rc < 0 {
            return Err(TpmError::Io(io::Error::last_os_error()));
        }
        Ok(())
    }

    pub fn read_kenv(name: &str) -> Option<String> {
        let c_name = std::ffi::CString::new(name).ok()?;
        let mut buf = [0u8; 256];
        // SAFETY: `c_name` is NUL-terminated and `buf` has capacity 256 (`KENV_MVALLEN + 1`).
        let rc = unsafe {
            libc::kenv(
                0,
                c_name.as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len() as libc::c_int,
            )
        };
        if rc < 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..nul]).ok().map(str::to_string)
    }
}

#[cfg(not(target_os = "freebsd"))]
mod freebsd {
    use super::*;
    use std::io;

    pub fn read_efi_var(_guid: EfiGuid, name: &str) -> Result<Option<Vec<u8>>> {
        let _ = encode_var_name_utf16(name)?;
        Err(TpmError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "/dev/efi is only available on FreeBSD",
        )))
    }

    pub fn write_efi_var(_guid: EfiGuid, name: &str, _attrib: u32, data: &[u8]) -> Result<()> {
        let _ = encode_var_name_utf16(name)?;
        if data.len() > MAX_EFI_VAR_BYTES {
            return Err(TpmError::BoundedLimit("EFI variable write exceeds maximum bound"));
        }
        Err(TpmError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "/dev/efi is only available on FreeBSD",
        )))
    }

    pub fn read_kenv(_name: &str) -> Option<String> {
        None
    }
}

pub use freebsd::{read_efi_var, read_kenv, write_efi_var};

/// Read live UEFI Secure Boot state (`SecureBoot`, `SetupMode`, `PK`, `KEK`, `db`, `dbx`) from `/dev/efi`.
pub fn read_secure_boot_status() -> Result<EfiSecureBootStatus> {
    let sb_bytes = read_efi_var(EFI_GLOBAL_VARIABLE_GUID, "SecureBoot")?;
    let sm_bytes = read_efi_var(EFI_GLOBAL_VARIABLE_GUID, "SetupMode")?;

    let secure_boot = match sb_bytes.as_deref() {
        Some([1]) => true,
        Some([0]) | None => false,
        Some(_) => {
            return Err(TpmError::Framing("SecureBoot UEFI variable has invalid length/value"));
        }
    };

    let setup_mode = match sm_bytes.as_deref() {
        Some(bytes) => SetupMode::from_efi_var_bytes(bytes)?,
        None => SetupMode::Unknown,
    };

    let pk_present = read_efi_var(EFI_GLOBAL_VARIABLE_GUID, "PK")?.is_some();
    let kek_present = read_efi_var(EFI_GLOBAL_VARIABLE_GUID, "KEK")?.is_some();
    let db_present = read_efi_var(EFI_IMAGE_SECURITY_DATABASE_GUID, "db")?.is_some();
    let dbx_present = read_efi_var(EFI_IMAGE_SECURITY_DATABASE_GUID, "dbx")?.is_some();

    Ok(EfiSecureBootStatus {
        secure_boot,
        setup_mode,
        pk_present,
        kek_present,
        db_present,
        dbx_present,
    })
}

/// Enroll authenticated Secure Boot variables (`db` -> `KEK` -> `PK`) live while in Setup Mode (`SetupMode == 1`).
pub fn enroll_auth_var_bundles(
    db_auth: &[u8],
    kek_auth: &[u8],
    pk_auth: &[u8],
) -> Result<EfiSecureBootStatus> {
    for (label, bytes) in [("db", db_auth), ("KEK", kek_auth), ("PK", pk_auth)] {
        if bytes.is_empty() {
            return Err(TpmError::InvalidArg(match label {
                "db" => "db.auth payload is empty",
                "KEK" => "KEK.auth payload is empty",
                _ => "PK.auth payload is empty",
            }));
        }
        if bytes.len() > MAX_AUTH_VAR_BYTES {
            return Err(TpmError::BoundedLimit("authenticated EFI variable exceeds MAX_AUTH_VAR_BYTES"));
        }
    }

    let initial = read_secure_boot_status()?;
    initial.setup_mode.require_setup()?;

    write_efi_var(
        EFI_IMAGE_SECURITY_DATABASE_GUID,
        "db",
        EFI_VAR_ATTR_TIME_AUTH,
        db_auth,
    )?;
    write_efi_var(EFI_GLOBAL_VARIABLE_GUID, "KEK", EFI_VAR_ATTR_TIME_AUTH, kek_auth)?;
    write_efi_var(EFI_GLOBAL_VARIABLE_GUID, "PK", EFI_VAR_ATTR_TIME_AUTH, pk_auth)?;

    let after = read_secure_boot_status()?;
    if after.setup_mode != SetupMode::User || !after.pk_present || !after.kek_present || !after.db_present {
        return Err(TpmError::Protocol(
            "UEFI did not transition to User Mode (SetupMode == 0) with PK/KEK/db present after enrolment",
        ));
    }
    Ok(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_name_encoding_includes_nul_and_bounds() {
        let (units, bytes) = encode_var_name_utf16("SetupMode").unwrap();
        assert_eq!(bytes, 20);
        assert_eq!(units, vec![b'S' as u16, b'e' as u16, b't' as u16, b'u' as u16, b'p' as u16, b'M' as u16, b'o' as u16, b'd' as u16, b'e' as u16, 0]);
        assert!(encode_var_name_utf16("").is_err());
        assert!(encode_var_name_utf16("bad\nname").is_err());
        assert!(encode_var_name_utf16(&"A".repeat(MAX_EFI_VAR_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn status_formatting_matches_cli_contract() {
        let st = EfiSecureBootStatus {
            secure_boot: true,
            setup_mode: SetupMode::User,
            pk_present: true,
            kek_present: true,
            db_present: true,
            dbx_present: false,
        };
        let txt = st.format_text();
        assert!(txt.contains("secure_boot: on\n"));
        assert!(txt.contains("setup_mode: false\n"));
        assert!(txt.contains("pk_present: true\n"));
        assert!(txt.contains("dbx_present: false\n"));
    }

    #[test]
    fn ioctl_encoding_matches_freebsd_header() {
        // `_IOWR('E', 4, 56)` and `_IOWR('E', 6, 56)` for 64-bit `struct efi_var_ioctl`.
        let get_nr: u32 = 0xC000_0000 | ((56u32 & 0x1fff) << 16) | ((b'E' as u32) << 8) | 4;
        let set_nr: u32 = 0xC000_0000 | ((56u32 & 0x1fff) << 16) | ((b'E' as u32) << 8) | 6;
        assert_eq!(get_nr, 0xC038_4504);
        assert_eq!(set_nr, 0xC038_4506);
    }

    #[test]
    fn non_freebsd_host_returns_unsupported_and_enforces_bounds() {
        if !cfg!(target_os = "freebsd") {
            assert!(read_efi_var(EFI_GLOBAL_VARIABLE_GUID, "SetupMode").is_err());
            let oversized = vec![1u8; MAX_EFI_VAR_BYTES + 1];
            assert!(write_efi_var(EFI_GLOBAL_VARIABLE_GUID, "PK", EFI_VAR_ATTR_TIME_AUTH, &oversized).is_err());
        }
    }
}
