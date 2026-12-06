//! TPM probing, known-bad firmware checks, and hardware tier classification (`tpm-boot.md` §3, §4.6).

use std::fmt;

use crate::client::TpmClient;
use crate::error::Result;
use crate::transport::{DevTpm, SwtpmSpec, SwtpmTransport, TpmTransport, TransportKind};
use crate::wire::{
    CapabilityData, PcrSelection, TPM_ALG_SHA1, TPM_ALG_SHA256, TPM_ALG_SHA384, TPM_ALG_SHA512,
    TPM_CAP_PCRS, TPM_CAP_TPM_PROPERTIES, TPM_PT_FIRMWARE_VERSION_1, TPM_PT_FIRMWARE_VERSION_2,
    TPM_PT_LOCKOUT_COUNTER, TPM_PT_LOCKOUT_INTERVAL, TPM_PT_LOCKOUT_RECOVERY,
    TPM_PT_MANUFACTURER, TPM_PT_MAX_AUTH_FAIL, TPM_PT_VENDOR_STRING_1, TPM_PT_VENDOR_STRING_4,
};

pub const MFR_AMD: u32 = u32::from_be_bytes(*b"AMD\0");
pub const MFR_IBM: u32 = u32::from_be_bytes(*b"IBM\0");
pub const MFR_IFX: u32 = u32::from_be_bytes(*b"IFX\0");
pub const MFR_INTC: u32 = u32::from_be_bytes(*b"INTC");
pub const MFR_MSFT: u32 = u32::from_be_bytes(*b"MSFT");
pub const MFR_NTC: u32 = u32::from_be_bytes(*b"NTC\0");
pub const MFR_STM: u32 = u32::from_be_bytes(*b"STM ");

/// Hardware tier defined in `docs/spec/tpm-boot.md` §3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareTier {
    /// Tier T: TPM 2.0 + Atrium Secure Boot + measured boot.
    T,
    /// Tier M: TPM 2.0 present (measured boot only, Microsoft-only SB, or swtpm).
    M,
    /// Tier N: No usable TPM present.
    N,
}

impl fmt::Display for HardwareTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HardwareTier::T => write!(f, "T"),
            HardwareTier::M => write!(f, "M"),
            HardwareTier::N => write!(f, "N"),
        }
    }
}

/// Physical or emulated TPM interface kind (`tpm-boot.md` §4.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TpmInterface {
    Crb,
    Tis,
    Spi,
    Swtpm,
    Unknown,
    None,
}

impl fmt::Display for TpmInterface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TpmInterface::Crb => write!(f, "crb"),
            TpmInterface::Tis => write!(f, "tis"),
            TpmInterface::Spi => write!(f, "spi"),
            TpmInterface::Swtpm => write!(f, "swtpm"),
            TpmInterface::Unknown => write!(f, "unknown"),
            TpmInterface::None => write!(f, "none"),
        }
    }
}

/// UEFI Secure Boot status probed from the host OS when available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureBootState {
    On,
    Off,
    Unknown,
}

impl fmt::Display for SecureBootState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecureBootState::On => write!(f, "on"),
            SecureBootState::Off => write!(f, "off"),
            SecureBootState::Unknown => write!(f, "unknown"),
        }
    }
}

/// Advisory for known-vulnerable TPM firmware (`tpm-boot.md` §4.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareAdvisory {
    pub id: &'static str,
    pub summary: &'static str,
    pub allow_sealing: bool,
    pub allow_device_bound_signing: bool,
}

/// Dictionary-attack lockout configuration read from the TPM (`tpm-boot.md` §4.2, §4.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockoutInfo {
    pub counter: u32,
    pub max_auth_fail: u32,
    pub lockout_interval_s: u32,
    pub lockout_recovery_s: u32,
}

/// Structured probe report produced by [`probe_client`] / `atrium-tpm probe`.
#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub present: bool,
    pub interface: TpmInterface,
    pub manufacturer_id: u32,
    pub manufacturer_code: String,
    pub manufacturer_name: &'static str,
    pub vendor_string: String,
    pub firmware_v1: u32,
    pub firmware_v2: u32,
    pub firmware_advisory: Option<FirmwareAdvisory>,
    pub pcr_banks: Vec<String>,
    pub loader_measured: bool,
    pub secure_boot: SecureBootState,
    pub setup_mode: Option<bool>,
    pub lockout: LockoutInfo,
    pub tier: HardwareTier,
}

impl ProbeReport {
    pub fn absent(secure_boot: SecureBootState) -> Self {
        Self::absent_with_setup_mode(secure_boot, None)
    }

    pub fn absent_with_setup_mode(
        secure_boot: SecureBootState,
        setup_mode: Option<bool>,
    ) -> Self {
        Self {
            present: false,
            interface: TpmInterface::None,
            manufacturer_id: 0,
            manufacturer_code: String::from("NONE"),
            manufacturer_name: "None",
            vendor_string: String::new(),
            firmware_v1: 0,
            firmware_v2: 0,
            firmware_advisory: None,
            pcr_banks: Vec::new(),
            loader_measured: false,
            secure_boot,
            setup_mode,
            lockout: LockoutInfo::default(),
            tier: HardwareTier::N,
        }
    }

    pub fn firmware_version_string(&self) -> String {
        let major = (self.firmware_v1 >> 16) & 0xFFFF;
        let minor = self.firmware_v1 & 0xFFFF;
        let build = (self.firmware_v2 >> 16) & 0xFFFF;
        let rev = self.firmware_v2 & 0xFFFF;
        format!("{major}.{minor}.{build}.{rev}")
    }

    /// Format a multi-line human-readable probe report.
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("present: {}\n", self.present));
        out.push_str(&format!("interface: {}\n", self.interface));
        if self.present {
            out.push_str(&format!(
                "manufacturer: {} ({})\n",
                self.manufacturer_code, self.manufacturer_name
            ));
            if !self.vendor_string.is_empty() {
                out.push_str(&format!("vendor_string: {}\n", self.vendor_string));
            }
            out.push_str(&format!(
                "firmware: {} (0x{:08x}, 0x{:08x})\n",
                self.firmware_version_string(),
                self.firmware_v1,
                self.firmware_v2
            ));
            match &self.firmware_advisory {
                Some(adv) => out.push_str(&format!(
                    "firmware_status: advisory {} ({}; sealing={}, signing={})\n",
                    adv.id, adv.summary, adv.allow_sealing, adv.allow_device_bound_signing
                )),
                None => out.push_str("firmware_status: ok\n"),
            }
            out.push_str(&format!("pcr_banks: {}\n", self.pcr_banks.join(", ")));
            out.push_str(&format!("loader_measured: {}\n", self.loader_measured));
            out.push_str(&format!("secure_boot: {}\n", self.secure_boot));
            if let Some(sm) = self.setup_mode {
                out.push_str(&format!("setup_mode: {sm}\n"));
            }
            out.push_str(&format!(
                "lockout: counter={} max_auth_fail={} interval_s={} recovery_s={}\n",
                self.lockout.counter,
                self.lockout.max_auth_fail,
                self.lockout.lockout_interval_s,
                self.lockout.lockout_recovery_s
            ));
        } else {
            out.push_str(&format!("secure_boot: {}\n", self.secure_boot));
            if let Some(sm) = self.setup_mode {
                out.push_str(&format!("setup_mode: {sm}\n"));
            }
        }
        out.push_str(&format!("tier: {}\n", self.tier));
        out
    }
}

/// Probe either a `swtpm` endpoint (if `swtpm_spec` is `Some`) or `/dev/tpm0`.
///
/// When `/dev/tpm0` does not exist or cannot be opened, returns an absent
/// [`ProbeReport`] with `tier = HardwareTier::N` instead of an error, unless
/// an explicit `--swtpm` endpoint was requested and failed.
pub fn probe_system(swtpm_spec: Option<&str>) -> Result<ProbeReport> {
    if let Some(spec_str) = swtpm_spec {
        let spec = SwtpmSpec::parse(spec_str)?;
        let transport = SwtpmTransport::connect(&spec)?;
        let mut client = TpmClient::new(transport);
        return probe_client(&mut client);
    }

    match DevTpm::open_default() {
        Ok(dev) => {
            let mut client = TpmClient::new(dev);
            probe_client(&mut client)
        }
        Err(_) => {
            let (sb, sm) = detect_secure_boot_and_mode();
            Ok(ProbeReport::absent_with_setup_mode(sb, sm))
        }
    }
}

/// Probe a connected [`TpmClient`].
pub fn probe_client<T: TpmTransport>(client: &mut TpmClient<T>) -> Result<ProbeReport> {
    let interface = match client.transport().kind() {
        TransportKind::SwtpmUnix | TransportKind::SwtpmTcp => TpmInterface::Swtpm,
        TransportKind::DevTpm => detect_freebsd_tpm_interface(),
    };

    let fixed_props = read_properties(client, TPM_PT_MANUFACTURER, 24)?;
    let var_props = read_properties(client, TPM_PT_LOCKOUT_COUNTER, 8)?;

    let manufacturer_id = find_prop(&fixed_props, TPM_PT_MANUFACTURER).unwrap_or(0);
    let firmware_v1 = find_prop(&fixed_props, TPM_PT_FIRMWARE_VERSION_1).unwrap_or(0);
    let firmware_v2 = find_prop(&fixed_props, TPM_PT_FIRMWARE_VERSION_2).unwrap_or(0);
    let vendor_string = decode_vendor_string(&fixed_props);

    let lockout = LockoutInfo {
        counter: find_prop(&var_props, TPM_PT_LOCKOUT_COUNTER).unwrap_or(0),
        max_auth_fail: find_prop(&var_props, TPM_PT_MAX_AUTH_FAIL).unwrap_or(0),
        lockout_interval_s: find_prop(&var_props, TPM_PT_LOCKOUT_INTERVAL).unwrap_or(0),
        lockout_recovery_s: find_prop(&var_props, TPM_PT_LOCKOUT_RECOVERY).unwrap_or(0),
    };

    let (_, pcr_cap) = client.get_capability(TPM_CAP_PCRS, 0, 8)?;
    let pcr_banks = match pcr_cap {
        CapabilityData::Pcrs(sels) => sels
            .into_iter()
            .filter(|s| s.bitmap.iter().any(|&b| b != 0))
            .map(|s| alg_name(s.hash_alg).to_string())
            .collect(),
        _ => Vec::new(),
    };

    let loader_measured = check_loader_measured(client).unwrap_or(false);
    let (secure_boot, setup_mode) = if interface == TpmInterface::Swtpm {
        (SecureBootState::Off, None)
    } else {
        detect_secure_boot_and_mode()
    };

    let firmware_advisory = check_firmware_advisory(manufacturer_id, firmware_v1, firmware_v2);
    let tier = match (interface, secure_boot, loader_measured) {
        (TpmInterface::None, _, _) => HardwareTier::N,
        (TpmInterface::Swtpm, _, _) => HardwareTier::M,
        (_, SecureBootState::On, true) => HardwareTier::T,
        _ => HardwareTier::M,
    };

    Ok(ProbeReport {
        present: true,
        interface,
        manufacturer_id,
        manufacturer_code: format_fourcc(manufacturer_id),
        manufacturer_name: manufacturer_friendly_name(manufacturer_id),
        vendor_string,
        firmware_v1,
        firmware_v2,
        firmware_advisory,
        pcr_banks,
        loader_measured,
        secure_boot,
        setup_mode,
        lockout,
        tier,
    })
}

/// Check known-vulnerable TPM firmware versions (`tpm-boot.md` §4.6).
///
/// Listed firmware may still be used for sealing (`allow_sealing = true`) but
/// must not be used for device-bound signing keys (`allow_device_bound_signing = false`).
pub fn check_firmware_advisory(
    manufacturer_id: u32,
    fw_v1: u32,
    fw_v2: u32,
) -> Option<FirmwareAdvisory> {
    let major = (fw_v1 >> 16) & 0xFFFF;
    let minor = fw_v1 & 0xFFFF;
    let build = (fw_v2 >> 16) & 0xFFFF;
    let rev = fw_v2 & 0xFFFF;

    if manufacturer_id == MFR_INTC {
        // Intel PTT TPM-FAIL timing leak (CVE-2019-16863 / INTEL-SA-00297).
        // CSME/PTT builds before the 2019-11 fix across 11.x/12.x/13.x/14.x and legacy 402.x.
        let vulnerable = match (major, minor) {
            (402, _) => true,
            (11, 8) => build < 70,
            (11, 11) => build < 70,
            (11, 12) => build < 70,
            (11, 22) => build < 70,
            (12, 0) => build < 49,
            (13, 0) => build < 20,
            (14, 0) => build < 11,
            _ => false,
        };
        if vulnerable {
            return Some(FirmwareAdvisory {
                id: "INTEL-SA-00297",
                summary: "Intel PTT TPM-FAIL ECDSA timing leak (2019); update system firmware",
                allow_sealing: true,
                allow_device_bound_signing: false,
            });
        }
    }

    if manufacturer_id == MFR_IFX {
        // Infineon ROCA (CVE-2017-15361, RSA key generation; Atrium uses ECC P-256).
        let _ = rev;
        let vulnerable = match major {
            4 => minor < 34,
            5 => minor < 62,
            6 => minor < 44,
            7 => minor < 63,
            13 => minor < 12,
            _ => false,
        };
        if vulnerable {
            return Some(FirmwareAdvisory {
                id: "CVE-2017-15361",
                summary: "Infineon ROCA vulnerable firmware (RSA); update TPM firmware",
                allow_sealing: true,
                allow_device_bound_signing: false,
            });
        }
    }

    if manufacturer_id == MFR_STM {
        // STMicroelectronics ST33TPHF20SPI TPM-FAIL (CVE-2019-16863).
        let vulnerable = match major {
            73 => minor < 4,
            74 => minor < 8,
            _ => false,
        };
        if vulnerable {
            return Some(FirmwareAdvisory {
                id: "CVE-2019-16863",
                summary: "STMicro TPM-FAIL ECDSA timing leak; update TPM firmware",
                allow_sealing: true,
                allow_device_bound_signing: false,
            });
        }
    }

    None
}

fn read_properties<T: TpmTransport>(
    client: &mut TpmClient<T>,
    start_prop: u32,
    count: u32,
) -> Result<Vec<(u32, u32)>> {
    let (_, cap) = client.get_capability(TPM_CAP_TPM_PROPERTIES, start_prop, count)?;
    match cap {
        CapabilityData::TpmProperties(props) => Ok(props),
        _ => Ok(Vec::new()),
    }
}

fn find_prop(props: &[(u32, u32)], key: u32) -> Option<u32> {
    props.iter().find(|&&(k, _)| k == key).map(|&(_, v)| v)
}

fn decode_vendor_string(props: &[(u32, u32)]) -> String {
    let mut bytes = Vec::with_capacity(16);
    for prop in TPM_PT_VENDOR_STRING_1..=TPM_PT_VENDOR_STRING_4 {
        if let Some(v) = find_prop(props, prop) {
            bytes.extend_from_slice(&v.to_be_bytes());
        }
    }
    let clean: Vec<u8> = bytes
        .into_iter()
        .take_while(|&b| b != 0)
        .filter(|b| b.is_ascii_graphic() || *b == b' ')
        .collect();
    String::from_utf8(clean)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn format_fourcc(id: u32) -> String {
    let raw = id.to_be_bytes();
    let mut s = String::new();
    for b in raw {
        if b == 0 {
            continue;
        }
        if b.is_ascii_graphic() || b == b' ' {
            s.push(char::from(b));
        } else {
            return format!("0x{id:08x}");
        }
    }
    if s.is_empty() {
        format!("0x{id:08x}")
    } else {
        s.trim().to_string()
    }
}

fn manufacturer_friendly_name(id: u32) -> &'static str {
    match id {
        MFR_AMD => "AMD",
        MFR_IBM => "IBM/swtpm",
        MFR_IFX => "Infineon",
        MFR_INTC => "Intel",
        MFR_MSFT => "Microsoft",
        MFR_NTC => "Nuvoton",
        MFR_STM => "STMicroelectronics",
        _ => "Unknown",
    }
}

fn alg_name(alg: u16) -> &'static str {
    match alg {
        TPM_ALG_SHA1 => "sha1",
        TPM_ALG_SHA256 => "sha256",
        TPM_ALG_SHA384 => "sha384",
        TPM_ALG_SHA512 => "sha512",
        _ => "other",
    }
}

fn check_loader_measured<T: TpmTransport>(client: &mut TpmClient<T>) -> Result<bool> {
    let sel = PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 8, 9])?;
    let res = client.pcr_read(&[sel])?;
    Ok(res.digests.iter().any(|d| {
        !d.is_empty() && d.iter().any(|&b| b != 0x00) && d.iter().any(|&b| b != 0xFF)
    }))
}

#[cfg(target_os = "freebsd")]
fn sysctl_string(name: &str) -> Option<String> {
    let c_name = std::ffi::CString::new(name).ok()?;
    let mut len: libc::size_t = 0;
    // SAFETY: `c_name` is NUL-terminated; querying buffer size passes null `oldp`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc != 0 || len == 0 || len > 512 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has capacity `len` and `len` is passed via `&mut len`.
    let rc2 = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc2 != 0 {
        return None;
    }
    let slice = buf.get(..len).unwrap_or(&buf);
    let trimmed = slice.split(|&b| b == 0).next().unwrap_or(&[]);
    std::str::from_utf8(trimmed).ok().map(str::to_string)
}

#[cfg(target_os = "freebsd")]
fn detect_freebsd_tpm_interface() -> TpmInterface {
    let desc = sysctl_string("dev.tpm.0.%desc").unwrap_or_default().to_ascii_lowercase();
    let parent = sysctl_string("dev.tpm.0.%parent").unwrap_or_default().to_ascii_lowercase();
    if desc.contains("crb") {
        TpmInterface::Crb
    } else if parent.contains("spibus") || desc.contains("spi") {
        TpmInterface::Spi
    } else if desc.contains("tis") || desc.contains("tpm") {
        TpmInterface::Tis
    } else {
        TpmInterface::Unknown
    }
}

#[cfg(not(target_os = "freebsd"))]
fn detect_freebsd_tpm_interface() -> TpmInterface {
    TpmInterface::Unknown
}

#[cfg(target_os = "freebsd")]
fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim() {
        "1" | "true" | "enabled" | "on" => Some(true),
        "0" | "false" | "disabled" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "freebsd")]
fn detect_secure_boot_and_mode() -> (SecureBootState, Option<bool>) {
    if let Ok(st) = crate::efi_var::read_secure_boot_status() {
        let setup_mode = match st.setup_mode {
            crate::secureboot::SetupMode::Setup => Some(true),
            crate::secureboot::SetupMode::User => Some(false),
            crate::secureboot::SetupMode::Unknown => None,
        };
        let sb = if st.secure_boot && st.setup_mode == crate::secureboot::SetupMode::User {
            SecureBootState::On
        } else {
            SecureBootState::Off
        };
        return (sb, setup_mode);
    }

    let kenv_sm = crate::efi_var::read_kenv("atrium.efi.setup_mode")
        .as_deref()
        .and_then(parse_bool_flag);
    if let Some(sb_on) = crate::efi_var::read_kenv("atrium.efi.secure_boot")
        .as_deref()
        .and_then(parse_bool_flag)
    {
        return (
            if sb_on {
                SecureBootState::On
            } else {
                SecureBootState::Off
            },
            kenv_sm,
        );
    }

    for key in ["machdep.efi_secureboot", "machdep.efi.secure_boot"] {
        if let Some(val) = sysctl_string(key).as_deref().and_then(parse_bool_flag) {
            return (
                if val {
                    SecureBootState::On
                } else {
                    SecureBootState::Off
                },
                kenv_sm,
            );
        }
    }

    (SecureBootState::Unknown, kenv_sm)
}

#[cfg(not(target_os = "freebsd"))]
fn detect_secure_boot_and_mode() -> (SecureBootState, Option<bool>) {
    (SecureBootState::Unknown, None)
}
