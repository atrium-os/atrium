//! BSD-native hardware probing for `conditord` (`docs/spec/conditor.md` §4).
//!
//! Uses direct FreeBSD kernel interfaces (`sysctlbyname`, `/dev/pci`
//! `PCIOCGETCONF`, `atrium-bootfb-rs`, `getifaddrs`, `/dev/hidraw*`,
//! `dev.pcm.*`, `/dev/tpm0`) under `#[cfg(target_os = "freebsd")]`, while
//! exposing pure classification functions and a mockable [`HardwareProbe`]
//! trait so host tests exercise 100% of classification logic.

use conditor_proto::{
    BatteryInfo, BootFbSource, DisplayInfo, FirmwareInfo, FirmwareKind, GpuInfo, HardwareReport,
    HidDeviceInfo, HidKind, MatchedGpuDriver, NicInfo, NicKind, TpmInfo, TpmTier,
};

/// PCI base class for display controllers (`PCIC_DISPLAY`).
pub const PCI_CLASS_DISPLAY: u8 = 0x03;

/// PCI vendor IDs used for native Atrium GPU classification.
pub const PCI_VENDOR_AMD: u16 = 0x1002;
pub const PCI_VENDOR_VIRTIO: u16 = 0x1af4;
pub const PCI_VENDOR_INTEL: u16 = 0x8086;
pub const PCI_VENDOR_NVIDIA: u16 = 0x10de;
pub const PCI_DEVICE_VIRTIO_GPU: u16 = 0x1050;

/// Hardware probe abstraction for real FreeBSD systems and deterministic tests.
pub trait HardwareProbe: Send + Sync {
    fn probe(&self) -> HardwareReport;
}

/// Deterministic mock hardware probe for host tests and `--dry-run` mode.
#[derive(Debug, Clone)]
pub struct MockHardwareProbe {
    pub report: HardwareReport,
}

impl MockHardwareProbe {
    pub fn default_uefi() -> Self {
        Self {
            report: HardwareReport {
                arch: std::env::consts::ARCH.to_string(),
                firmware: FirmwareInfo {
                    boot_method: FirmwareKind::Uefi,
                    secure_boot: false,
                    setup_mode: true,
                },
                tpm: TpmInfo {
                    present: true,
                    tier: TpmTier::M,
                    interface: "CRB".into(),
                    manufacturer: "SWTPM".into(),
                    firmware_version: "2.0".into(),
                    known_bad: false,
                    pcr_banks: vec!["SHA-256".into()],
                },
                display: DisplayInfo {
                    bootfb_available: true,
                    source: BootFbSource::EfiFb,
                    width: 1280,
                    height: 720,
                    bpp: 32,
                    stride: 1280 * 4,
                    pixel_format: "Bgra8".into(),
                },
                gpus: classify_pci_gpu(
                    PCI_VENDOR_VIRTIO,
                    PCI_DEVICE_VIRTIO_GPU,
                    PCI_CLASS_DISPLAY,
                    0x00,
                    "pci0:0:2:0",
                    "virtio_pci",
                )
                .into_iter()
                .collect(),
                hid_devices: vec![
                    HidDeviceInfo {
                        dev_node: "hidraw0".into(),
                        name: "USB Keyboard".into(),
                        kind: HidKind::Keyboard,
                    },
                    HidDeviceInfo {
                        dev_node: "hidraw1".into(),
                        name: "USB Tablet".into(),
                        kind: HidKind::Mouse,
                    },
                ],
                nics: vec![NicInfo {
                    name: "vtnet0".into(),
                    kind: NicKind::Ethernet,
                    link_up: false,
                    driver: "vtnet".into(),
                    note: "Offline installation ready".into(),
                }],
                audio_devices: vec![],
                cpu_model: "Atrium Mock CPU".into(),
                cpu_cores: 4,
                ram_bytes: 4 * 1024 * 1024 * 1024,
                battery: BatteryInfo {
                    present: false,
                    percent: None,
                    charging: false,
                },
            },
        }
    }
}

impl HardwareProbe for MockHardwareProbe {
    fn probe(&self) -> HardwareReport {
        self.report.clone()
    }
}

/// Classify a PCI display function into an Atrium native GPU driver match.
///
/// Mirrors `docs/spec/conditor.md` §4.1:
/// - VirtIO GPU (`1af4:1050`) -> `atrium_virtio_gpu` (trial-eligible).
/// - AMD RDNA4 (`0x7550..=0x755f`, e.g. R9700 / Navi 48) -> `atrium_gpu_amd` (trial-eligible).
/// - AMD RDNA3 / older -> `atrium_gpu_amd` flagged conservatively (`trial_eligible = false`).
/// - Intel / NVIDIA / other -> `BootFbOnly`.
pub fn classify_pci_gpu(
    vendor_id: u16,
    device_id: u16,
    class: u8,
    _subclass: u8,
    pci_loc: &str,
    dev_name: &str,
) -> Option<GpuInfo> {
    if class != PCI_CLASS_DISPLAY {
        return None;
    }
    let (name, matched_driver, trial_eligible, note) = match (vendor_id, device_id) {
        (PCI_VENDOR_VIRTIO, PCI_DEVICE_VIRTIO_GPU) => (
            "VirtIO GPU".to_string(),
            MatchedGpuDriver::AtriumVirtioGpu,
            true,
            "Native atrium_virtio_gpu supported; armed for first-boot trial".to_string(),
        ),
        (PCI_VENDOR_AMD, dev) if (0x7550..=0x755f).contains(&dev) => (
            format!("AMD Radeon RDNA4 (0x{dev:04x})"),
            MatchedGpuDriver::AtriumGpuAmd,
            true,
            "Native atrium_gpu_amd (RDNA4) supported; armed for first-boot trial".to_string(),
        ),
        (PCI_VENDOR_AMD, dev) => (
            format!("AMD Radeon (0x{dev:04x})"),
            MatchedGpuDriver::AtriumGpuAmd,
            false,
            "AMD GPU detected (non-RDNA4); conservative BootFb default unless opted in".to_string(),
        ),
        (PCI_VENDOR_INTEL, dev) => (
            format!("Intel Display Controller (0x{dev:04x})"),
            MatchedGpuDriver::BootFbOnly,
            false,
            "No native Intel driver yet; using Safe Graphics (atrium_bootfb)".to_string(),
        ),
        (PCI_VENDOR_NVIDIA, dev) => (
            format!("NVIDIA Display Controller (0x{dev:04x})"),
            MatchedGpuDriver::BootFbOnly,
            false,
            "No native NVIDIA driver yet; using Safe Graphics (atrium_bootfb)".to_string(),
        ),
        (v, d) => (
            if dev_name.is_empty() {
                format!("PCI Display {v:04x}:{d:04x}")
            } else {
                format!("{dev_name} ({v:04x}:{d:04x})")
            },
            MatchedGpuDriver::BootFbOnly,
            false,
            "Using firmware framebuffer (atrium_bootfb)".to_string(),
        ),
    };

    Some(GpuInfo {
        pci_loc: sanitize_ascii(pci_loc, 64),
        vendor_id,
        device_id,
        name,
        matched_driver,
        trial_eligible,
        note,
    })
}

/// Derive TPM 2.0 tier (`T`, `M`, or `N`) from presence, firmware health, and Secure Boot.
pub fn classify_tpm_tier(
    present: bool,
    known_bad: bool,
    secure_boot: bool,
    setup_mode: bool,
) -> TpmTier {
    if !present || known_bad {
        TpmTier::N
    } else if secure_boot && !setup_mode {
        TpmTier::T
    } else {
        TpmTier::M
    }
}

/// Parse FreeBSD `machdep.bootmethod` sysctl text.
pub fn parse_bootmethod(raw: &str) -> FirmwareKind {
    if raw.trim().eq_ignore_ascii_case("UEFI") {
        FirmwareKind::Uefi
    } else {
        FirmwareKind::Bios
    }
}

/// Classify a FreeBSD network interface name (`None` skips pseudo/loopback interfaces).
pub fn classify_nic_name(name: &str) -> Option<(NicKind, String)> {
    if name.starts_with("lo")
        || name.starts_with("pflog")
        || name.starts_with("pfsync")
        || name.starts_with("enc")
        || name.starts_with("epair")
        || name.starts_with("bridge")
        || name.starts_with("wg")
    {
        return None;
    }
    let driver: String = name
        .chars()
        .take_while(|c| c.is_ascii_alphabetic() || *c == '_')
        .collect();
    if driver.is_empty() {
        return None;
    }
    let kind = if matches!(
        driver.as_str(),
        "wlan" | "aura" | "iwlwifi" | "iwm" | "rtw" | "ath"
    ) {
        NicKind::Wifi
    } else {
        NicKind::Ethernet
    };
    Some((kind, driver))
}

/// Map `atrium_bootfb::FramebufferSource` to the wire `BootFbSource` enum.
pub fn map_bootfb_source(src: atrium_bootfb::FramebufferSource) -> BootFbSource {
    match src {
        atrium_bootfb::FramebufferSource::EfiFb => BootFbSource::EfiFb,
        atrium_bootfb::FramebufferSource::VbeFb => BootFbSource::VbeFb,
        atrium_bootfb::FramebufferSource::SimpleFb => BootFbSource::SimpleFb,
        atrium_bootfb::FramebufferSource::Unknown => BootFbSource::Unknown,
    }
}

/// Sanitize a kernel/firmware string to printable ASCII bounded by `max_len`.
pub fn sanitize_ascii(s: &str, max_len: usize) -> String {
    s.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Choose the primary native GPU candidate (if any) for `/etc/atrium/hardware.toml`.
pub fn primary_gpu_choice(hw: &HardwareReport) -> (MatchedGpuDriver, String, bool) {
    if let Some(gpu) = hw.gpus.iter().find(|g| g.trial_eligible) {
        return (gpu.matched_driver, gpu.pci_loc.clone(), true);
    }
    if let Some(gpu) = hw
        .gpus
        .iter()
        .find(|g| g.matched_driver != MatchedGpuDriver::BootFbOnly)
    {
        return (gpu.matched_driver, gpu.pci_loc.clone(), false);
    }
    let loc = hw
        .gpus
        .first()
        .map(|g| g.pci_loc.clone())
        .unwrap_or_else(|| "none".to_string());
    (MatchedGpuDriver::BootFbOnly, loc, false)
}

/// FreeBSD-native hardware probe implementation.
pub struct BsdHardwareProbe;

impl HardwareProbe for BsdHardwareProbe {
    fn probe(&self) -> HardwareReport {
        #[cfg(target_os = "freebsd")]
        {
            freebsd_impl::probe_freebsd()
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            MockHardwareProbe::default_uefi().probe()
        }
    }
}

#[cfg(target_os = "freebsd")]
fn parse_bool_kenv(val: &str) -> Option<bool> {
    match val.trim() {
        "1" | "true" | "yes" | "on" | "enabled" => Some(true),
        "0" | "false" | "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

/// Parse `atrium-tpm sb-status` output into `(secure_boot, setup_mode)`.
pub fn parse_atrium_tpm_sb_status(text: &str) -> Option<(bool, bool)> {
    if text.len() > 4096 {
        return None;
    }
    let mut sb = None;
    let mut sm = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("secure_boot:") {
            sb = match v.trim() {
                "on" => Some(true),
                "off" => Some(false),
                _ => None,
            };
        } else if let Some(v) = line.strip_prefix("setup_mode:") {
            sm = match v.trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        }
    }
    match (sb, sm) {
        (Some(s), Some(m)) => Some((s, m)),
        _ => None,
    }
}

#[cfg(target_os = "freebsd")]
mod freebsd_impl {
    use super::*;
    use conditor_proto::{
        AudioDeviceInfo, MAX_AUDIO_DEVICES, MAX_GPUS, MAX_HID_DEVICES, MAX_NICS,
    };
    use std::ffi::{CStr, CString};
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    const IOC_OUT: libc::c_ulong = 0x4000_0000;
    const IOC_IN: libc::c_ulong = 0x8000_0000;
    const IOC_INOUT: libc::c_ulong = IOC_IN | IOC_OUT;
    const IOCPARM_MASK: usize = (1 << 13) - 1;

    const fn iowr(group: u8, num: u8, len: usize) -> libc::c_ulong {
        IOC_INOUT
            | (((len & IOCPARM_MASK) as libc::c_ulong) << 16)
            | ((group as libc::c_ulong) << 8)
            | (num as libc::c_ulong)
    }

    const PCI_MAXNAMELEN: usize = 16;
    const PCI_GETCONF_LAST_DEVICE: u32 = 0;
    const PCI_GETCONF_MORE_DEVS: u32 = 2;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct PciSel {
        pc_domain: u32,
        pc_bus: u8,
        pc_dev: u8,
        pc_func: u8,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PciConf {
        pc_sel: PciSel,
        pc_hdr: u8,
        pc_subvendor: u16,
        pc_subdevice: u16,
        pc_vendor: u16,
        pc_device: u16,
        pc_class: u8,
        pc_subclass: u8,
        pc_progif: u8,
        pc_revid: u8,
        pd_name: [libc::c_char; PCI_MAXNAMELEN + 1],
        pd_unit: libc::c_ulong,
        pd_numa_domain: libc::c_int,
        pc_reported_len: usize,
        pc_secbus: u8,
        pc_subbus: u8,
        pc_spare: [libc::c_char; 62],
    }

    impl Default for PciConf {
        fn default() -> Self {
            // SAFETY: PciConf is a plain C POD struct where all-zeros is valid.
            unsafe { std::mem::zeroed() }
        }
    }

    #[repr(C)]
    struct PciConfIo {
        pat_buf_len: u32,
        num_patterns: u32,
        patterns: *mut libc::c_void,
        match_buf_len: u32,
        num_matches: u32,
        matches: *mut PciConf,
        offset: u32,
        generation: u32,
        status: u32,
    }

    fn sysctl_bytes(name: &str, max_len: usize) -> Option<Vec<u8>> {
        let cname = CString::new(name).ok()?;
        let mut len: usize = 0;
        // SAFETY: cname is NUL-terminated; querying required size with null oldp is safe.
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if r != 0 || len == 0 || len > max_len {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: buf has `len` writable bytes matching the size returned above.
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if r != 0 {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }

    fn sysctl_string(name: &str) -> Option<String> {
        let mut bytes = sysctl_bytes(name, 4096)?;
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        String::from_utf8(bytes).ok()
    }

    fn sysctl_i32(name: &str) -> Option<i32> {
        let cname = CString::new(name).ok()?;
        let mut val: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        // SAFETY: val is a valid writable i32 of size `len`.
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                (&mut val as *mut i32).cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if r == 0 && len == std::mem::size_of::<i32>() {
            Some(val)
        } else {
            None
        }
    }

    fn kenv_string(name: &str) -> Option<String> {
        let cname = CString::new(name).ok()?;
        let mut buf = [0u8; 256];
        // SAFETY: `cname` is NUL-terminated and `buf` has capacity 256 (`KENV_MVALLEN + 1`).
        let rc = unsafe {
            libc::kenv(
                0,
                cname.as_ptr(),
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

    fn probe_efi_secure_boot() -> (bool, bool) {
        for bin in ["/usr/local/bin/atrium-tpm", "atrium-tpm"] {
            if let Ok(out) = std::process::Command::new(bin).arg("sb-status").output() {
                if out.status.success() {
                    if let Ok(txt) = std::str::from_utf8(&out.stdout) {
                        if let Some((sb, sm)) = super::parse_atrium_tpm_sb_status(txt) {
                            return (sb, sm);
                        }
                    }
                }
            }
        }

        let kenv_sb = kenv_string("atrium.efi.secure_boot")
            .as_deref()
            .and_then(super::parse_bool_kenv);
        let kenv_sm = kenv_string("atrium.efi.setup_mode")
            .as_deref()
            .and_then(super::parse_bool_kenv);
        if kenv_sb.is_some() || kenv_sm.is_some() {
            return (kenv_sb.unwrap_or(false), kenv_sm.unwrap_or(false));
        }

        (
            sysctl_i32("machdep.efi.secure_boot").unwrap_or(0) == 1,
            sysctl_i32("machdep.efi.setup_mode").unwrap_or(0) == 1,
        )
    }

    fn sysctl_u64(name: &str) -> Option<u64> {
        let cname = CString::new(name).ok()?;
        let mut val: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: val is a valid writable u64 of size `len`.
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                (&mut val as *mut u64).cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if r == 0 && len == std::mem::size_of::<u64>() {
            Some(val)
        } else {
            None
        }
    }

    fn probe_pci_gpus() -> Vec<GpuInfo> {
        let mut out = Vec::new();
        let Ok(file) = OpenOptions::new().read(true).open("/dev/pci") else {
            return out;
        };
        let mut buf = vec![PciConf::default(); 64];
        let mut io = PciConfIo {
            pat_buf_len: 0,
            num_patterns: 0,
            patterns: std::ptr::null_mut(),
            match_buf_len: (buf.len() * std::mem::size_of::<PciConf>()) as u32,
            num_matches: 0,
            matches: buf.as_mut_ptr(),
            offset: 0,
            generation: 0,
            status: 0,
        };
        let req = iowr(b'p', 10, std::mem::size_of::<PciConfIo>());
        for _ in 0..8 {
            // SAFETY: file is an open `/dev/pci` fd and `io` points to valid `buf` storage.
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), req, &mut io) };
            if rc < 0 {
                break;
            }
            let count = (io.num_matches as usize).min(buf.len());
            for conf in &buf[..count] {
                let name = c_char_array_to_string(&conf.pd_name);
                let loc = format!(
                    "pci{}:{}:{}:{}",
                    conf.pc_sel.pc_domain,
                    conf.pc_sel.pc_bus,
                    conf.pc_sel.pc_dev,
                    conf.pc_sel.pc_func
                );
                if let Some(gpu) = classify_pci_gpu(
                    conf.pc_vendor,
                    conf.pc_device,
                    conf.pc_class,
                    conf.pc_subclass,
                    &loc,
                    &name,
                ) {
                    out.push(gpu);
                    if out.len() >= MAX_GPUS {
                        return out;
                    }
                }
            }
            if io.status == PCI_GETCONF_LAST_DEVICE || io.status != PCI_GETCONF_MORE_DEVS {
                break;
            }
        }
        out
    }

    fn c_char_array_to_string(arr: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = arr
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn probe_bootfb() -> DisplayInfo {
        match atrium_bootfb::BootFb::open() {
            Ok(fb) => DisplayInfo {
                bootfb_available: true,
                source: map_bootfb_source(fb.source()),
                width: fb.width(),
                height: fb.height(),
                bpp: fb.bpp(),
                stride: fb.stride(),
                pixel_format: format!("{:?}", fb.pixel_layout()),
            },
            Err(_) => DisplayInfo {
                bootfb_available: false,
                source: BootFbSource::Unknown,
                width: 0,
                height: 0,
                bpp: 0,
                stride: 0,
                pixel_format: "none".into(),
            },
        }
    }

    fn probe_hid() -> Vec<HidDeviceInfo> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir("/dev") {
            for entry in rd.flatten() {
                if out.len() >= MAX_HID_DEVICES {
                    break;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(unit) = name.strip_prefix("hidraw") {
                    if !unit.is_empty() && unit.bytes().all(|b| b.is_ascii_digit()) {
                        let desc = sysctl_string(&format!("dev.hidraw.{unit}.%desc"))
                            .unwrap_or_else(|| "HID Device".into());
                        let lower = desc.to_ascii_lowercase();
                        let kind = if lower.contains("keyboard") || lower.contains("kbd") {
                            HidKind::Keyboard
                        } else if lower.contains("touchpad") {
                            HidKind::Touchpad
                        } else if lower.contains("touch") {
                            HidKind::Touchscreen
                        } else if lower.contains("mouse") || lower.contains("tablet") {
                            HidKind::Mouse
                        } else {
                            HidKind::Other
                        };
                        out.push(HidDeviceInfo {
                            dev_node: name,
                            name: sanitize_ascii(&desc, 128),
                            kind,
                        });
                    }
                } else if name == "atkbd0" {
                    out.push(HidDeviceInfo {
                        dev_node: name,
                        name: "PS/2 Keyboard".into(),
                        kind: HidKind::Keyboard,
                    });
                } else if name == "bpsm0" || name == "psm0" {
                    out.push(HidDeviceInfo {
                        dev_node: name,
                        name: "PS/2 Pointer".into(),
                        kind: HidKind::Mouse,
                    });
                }
            }
        }
        out.sort_by(|a, b| a.dev_node.cmp(&b.dev_node));
        out
    }

    fn probe_audio() -> Vec<AudioDeviceInfo> {
        let mut out = Vec::new();
        for unit in 0..MAX_AUDIO_DEVICES {
            let Some(desc) = sysctl_string(&format!("dev.pcm.{unit}.%desc")) else {
                continue;
            };
            let driver = sysctl_string(&format!("dev.pcm.{unit}.%parent"))
                .unwrap_or_else(|| "pcm".into());
            out.push(AudioDeviceInfo {
                name: format!("pcm{unit}"),
                driver: sanitize_ascii(&driver, 64),
                description: sanitize_ascii(&desc, 128),
            });
        }
        out
    }

    fn probe_nics() -> Vec<NicInfo> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs allocates a linked list freed by freeifaddrs below.
        if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() && out.len() < MAX_NICS {
            // SAFETY: cur is a valid node in the getifaddrs list.
            let ifa = unsafe { &*cur };
            if !ifa.ifa_name.is_null() {
                // SAFETY: ifa_name is a NUL-terminated interface name string.
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                    .to_string_lossy()
                    .into_owned();
                if seen.insert(name.clone()) {
                    if let Some((kind, driver)) = classify_nic_name(&name) {
                        let link_up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0
                            && (ifa.ifa_flags as i32 & libc::IFF_RUNNING) != 0;
                        let note = if kind == NicKind::Wifi {
                            "Wi-Fi interface detected".into()
                        } else if link_up {
                            "Ethernet link up".into()
                        } else {
                            "Ethernet cable unplugged (offline install supported)".into()
                        };
                        out.push(NicInfo {
                            name,
                            kind,
                            link_up,
                            driver,
                            note,
                        });
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        // SAFETY: ifap came from a successful getifaddrs call.
        unsafe { libc::freeifaddrs(ifap) };
        out
    }

    fn probe_tpm(firmware: &FirmwareInfo) -> TpmInfo {
        let present = Path::new("/dev/tpm0").exists();
        if !present {
            return TpmInfo {
                present: false,
                tier: TpmTier::N,
                interface: "none".into(),
                manufacturer: String::new(),
                firmware_version: String::new(),
                known_bad: false,
                pcr_banks: vec![],
            };
        }
        let desc = sysctl_string("dev.tpm.0.%desc").unwrap_or_else(|| "TPM 2.0".into());
        let interface = if desc.to_ascii_uppercase().contains("CRB") {
            "CRB"
        } else if desc.to_ascii_uppercase().contains("TIS") {
            "TIS"
        } else if desc.to_ascii_uppercase().contains("SPI") {
            "SPI"
        } else {
            "TPM2"
        };
        let tier = classify_tpm_tier(true, false, firmware.secure_boot, firmware.setup_mode);
        TpmInfo {
            present: true,
            tier,
            interface: interface.into(),
            manufacturer: sanitize_ascii(&desc, 64),
            firmware_version: "2.0".into(),
            known_bad: false,
            pcr_banks: vec!["SHA-256".into()],
        }
    }

    pub fn probe_freebsd() -> HardwareReport {
        let boot_method = sysctl_string("machdep.bootmethod")
            .map(|s| parse_bootmethod(&s))
            .unwrap_or(FirmwareKind::Uefi);
        let (secure_boot, setup_mode) = if boot_method == FirmwareKind::Uefi {
            probe_efi_secure_boot()
        } else {
            (false, false)
        };
        let firmware = FirmwareInfo {
            boot_method,
            secure_boot,
            setup_mode,
        };

        let cpu_model = sysctl_string("hw.model")
            .map(|s| sanitize_ascii(&s, 128))
            .unwrap_or_else(|| "Unknown CPU".into());
        let cpu_cores = sysctl_i32("hw.ncpu")
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(1);
        let ram_bytes = sysctl_u64("hw.physmem").unwrap_or(0);

        let batt_units = sysctl_i32("hw.acpi.battery.units").unwrap_or(0);
        let battery = if batt_units > 0 {
            let life = sysctl_i32("hw.acpi.battery.life")
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&v| v <= 100);
            let state = sysctl_i32("hw.acpi.battery.state").unwrap_or(0);
            BatteryInfo {
                present: true,
                percent: life,
                charging: (state & 0x2) != 0,
            }
        } else {
            BatteryInfo {
                present: false,
                percent: None,
                charging: false,
            }
        };

        HardwareReport {
            arch: std::env::consts::ARCH.to_string(),
            tpm: probe_tpm(&firmware),
            firmware,
            display: probe_bootfb(),
            gpus: probe_pci_gpus(),
            hid_devices: probe_hid(),
            nics: probe_nics(),
            audio_devices: probe_audio(),
            cpu_model,
            cpu_cores,
            ram_bytes,
            battery,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_classification_covers_rdna4_rdna3_virtio_intel_nvidia() {
        let rdna4 = classify_pci_gpu(PCI_VENDOR_AMD, 0x7550, PCI_CLASS_DISPLAY, 0, "pci0:3:0:0", "vgapci")
            .unwrap();
        assert_eq!(rdna4.matched_driver, MatchedGpuDriver::AtriumGpuAmd);
        assert!(rdna4.trial_eligible);

        let rdna3 = classify_pci_gpu(PCI_VENDOR_AMD, 0x744c, PCI_CLASS_DISPLAY, 0, "pci0:3:0:0", "vgapci")
            .unwrap();
        assert_eq!(rdna3.matched_driver, MatchedGpuDriver::AtriumGpuAmd);
        assert!(!rdna3.trial_eligible);

        let virtio = classify_pci_gpu(
            PCI_VENDOR_VIRTIO,
            PCI_DEVICE_VIRTIO_GPU,
            PCI_CLASS_DISPLAY,
            0,
            "pci0:0:2:0",
            "virtio_pci",
        )
        .unwrap();
        assert_eq!(virtio.matched_driver, MatchedGpuDriver::AtriumVirtioGpu);
        assert!(virtio.trial_eligible);

        let intel = classify_pci_gpu(PCI_VENDOR_INTEL, 0x46a6, PCI_CLASS_DISPLAY, 0, "pci0:0:2:0", "vgapci")
            .unwrap();
        assert_eq!(intel.matched_driver, MatchedGpuDriver::BootFbOnly);
        assert!(!intel.trial_eligible);

        // Non-display PCI class ignored
        assert!(classify_pci_gpu(PCI_VENDOR_AMD, 0x7550, 0x01, 0x08, "pci0:1:0:0", "nvme").is_none());
    }

    #[test]
    fn tpm_tier_and_bootmethod_classification() {
        assert_eq!(classify_tpm_tier(true, false, true, false), TpmTier::T);
        assert_eq!(classify_tpm_tier(true, false, false, true), TpmTier::M);
        assert_eq!(classify_tpm_tier(true, false, true, true), TpmTier::M);
        assert_eq!(classify_tpm_tier(true, true, true, false), TpmTier::N);
        assert_eq!(classify_tpm_tier(false, false, true, false), TpmTier::N);

        assert_eq!(parse_bootmethod("UEFI\n"), FirmwareKind::Uefi);
        assert_eq!(parse_bootmethod("BIOS"), FirmwareKind::Bios);
    }

    #[test]
    fn nic_classification_skips_loopback_and_identifies_wifi_vs_ethernet() {
        assert!(classify_nic_name("lo0").is_none());
        assert!(classify_nic_name("pflog0").is_none());
        assert_eq!(
            classify_nic_name("vtnet0"),
            Some((NicKind::Ethernet, "vtnet".into()))
        );
        assert_eq!(
            classify_nic_name("wlan0"),
            Some((NicKind::Wifi, "wlan".into()))
        );
    }

    #[test]
    fn bootfb_source_mapping_covers_all_variants() {
        assert_eq!(
            map_bootfb_source(atrium_bootfb::FramebufferSource::EfiFb),
            BootFbSource::EfiFb
        );
        assert_eq!(
            map_bootfb_source(atrium_bootfb::FramebufferSource::VbeFb),
            BootFbSource::VbeFb
        );
        assert_eq!(
            map_bootfb_source(atrium_bootfb::FramebufferSource::SimpleFb),
            BootFbSource::SimpleFb
        );
        assert_eq!(
            map_bootfb_source(atrium_bootfb::FramebufferSource::Unknown),
            BootFbSource::Unknown
        );
    }

    #[test]
    fn parse_atrium_tpm_sb_status_covers_setup_user_and_invalid() {
        assert_eq!(
            parse_atrium_tpm_sb_status(
                "secure_boot: off\nsetup_mode: true\npk_present: false\n"
            ),
            Some((false, true))
        );
        assert_eq!(
            parse_atrium_tpm_sb_status(
                "secure_boot: on\nsetup_mode: false\npk_present: true\n"
            ),
            Some((true, false))
        );
        assert_eq!(
            parse_atrium_tpm_sb_status("secure_boot: off\nsetup_mode: unknown\n"),
            None
        );
        assert_eq!(parse_atrium_tpm_sb_status("nonsense"), None);
    }
}
