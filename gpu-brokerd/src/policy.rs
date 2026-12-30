//! GPU isolation allowlist (`PROVEN_GPUS`), multi-GPU placement policy
//! (`docs/spec/gpu-placement.md`), per-user Curia GPU policy loading
//! (`/var/db/atrium/<user>/gpu-policy.toml`), and atomic status output.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use atrium_gpu::amd::{
    Caps, FEAT_ACCOUNT_PER_JAIL, FEAT_CACHE_ISOLATED, FEAT_RESET_CHARGED, ISA_AMD_RDNA2,
    ISA_AMD_RDNA4, SEC_FLOOR_REQUIRED,
};
use serde::Deserialize;

use crate::proto::{TargetBudget, ThermalTier};

/// Required legacy capability floor for pre-v3 drivers without `CAP_SECURITY_FLOOR`.
pub const REQUIRED_ISOLATION_FEATURES: u32 =
    FEAT_RESET_CHARGED | FEAT_ACCOUNT_PER_JAIL | FEAT_CACHE_ISOLATED;

/// Maximum per-user `gpu-policy.toml` file size (16 KiB, spec §6.3).
pub const MAX_POLICY_FILE_BYTES: u64 = 16 * 1024;
/// Maximum per-app override sections allowed in `gpu-policy.toml`.
pub const MAX_POLICY_APPS: usize = 256;

/// Isolation-proven GPU architecture allowlist (`(isa_family, isa_revision)`).
/// Only architectures that have passed the Atrium GPU isolation & recovery
/// gates are eligible for untrusted app minting; unattested GPUs still permit
/// compositor-only scanout minting (spec §3.2.2a).
pub const PROVEN_GPUS: &[(u32, u32)] = &[
    (ISA_AMD_RDNA2, 0x1036), // Ryzen 7000/9000 gfx1036 iGPU
    (ISA_AMD_RDNA4, 0x1201), // Radeon AI PRO R9700 gfx1201 dGPU
];

/// Evaluated device record used by multi-GPU placement.
#[derive(Debug, Clone)]
pub struct DevicePolicyInfo {
    pub gpu_index: u32,
    pub isa_family: u32,
    pub isa_revision: u32,
    pub isa_name: String,
    pub vram_bytes: u64,
    pub features: u32,
    pub security_floor: Option<u64>,
    pub proven_isolation: bool,
    pub is_integrated: bool,
    pub drives_display: bool,
    pub sleeping: bool,
}

impl DevicePolicyInfo {
    pub fn from_caps(gpu_index: u32, caps: &Caps, drives_display: bool) -> Self {
        let proven_isolation = is_gpu_proven(caps);
        let is_integrated = caps.isa_family == ISA_AMD_RDNA2 && caps.vram_bytes <= (2u64 << 30);
        Self {
            gpu_index,
            isa_family: caps.isa_family,
            isa_revision: caps.isa_revision,
            isa_name: caps.isa_name.clone(),
            vram_bytes: caps.vram_bytes,
            features: caps.features,
            security_floor: caps.security_floor,
            proven_isolation,
            is_integrated,
            drives_display,
            sleeping: false,
        }
    }
}

/// Returns `true` iff `caps` passes BOTH:
/// 1. Kernel self-attestation:
///    - On ABI v3 (`abi_major >= 3` or `CAP_SECURITY_FLOOR` present):
///      `(security_floor & SEC_FLOOR_REQUIRED) == SEC_FLOOR_REQUIRED`.
///    - On pre-v3 drivers (no `CAP_SECURITY_FLOOR`, `abi_major < 3`):
///      `(features & REQUIRED_ISOLATION_FEATURES) == REQUIRED_ISOLATION_FEATURES`.
/// 2. Broker operator allowlist (`PROVEN_GPUS` — a driver can never bypass quarantine).
pub fn is_gpu_proven(caps: &Caps) -> bool {
    let floor_ok = match caps.security_floor {
        Some(floor) => (floor & SEC_FLOOR_REQUIRED) == SEC_FLOOR_REQUIRED,
        None if caps.abi_major >= 3 => false,
        None => (caps.features & REQUIRED_ISOLATION_FEATURES) == REQUIRED_ISOLATION_FEATURES,
    };
    if !floor_ok {
        return false;
    }
    PROVEN_GPUS
        .iter()
        .any(|&(fam, rev)| fam == caps.isa_family && rev == caps.isa_revision)
}

/// App manifest `[gpu] preference` hint (delivered via `Response::Door`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuPreference {
    Auto,
    LowPower,
    HighPerformance,
}

impl GpuPreference {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("low-power") | Some("low_power") | Some("integrated") => Self::LowPower,
            Some("high-performance") | Some("high_performance") | Some("discrete") => {
                Self::HighPerformance
            }
            _ => Self::Auto,
        }
    }
}

/// Select the single physical GPU index for an app session (`gpu-placement.md` §3).
/// Returns `None` if no GPU is isolation-proven (caller falls back to CPU executor).
pub fn choose_app_gpu(
    devices: &[DevicePolicyInfo],
    pref: GpuPreference,
    on_battery: bool,
    thermal: ThermalTier,
) -> Option<u32> {
    let proven: Vec<&DevicePolicyInfo> = devices.iter().filter(|d| d.proven_isolation).collect();
    if proven.is_empty() {
        return None;
    }
    if proven.len() == 1 {
        return Some(proven[0].gpu_index);
    }

    let prefer_igpu = match pref {
        GpuPreference::LowPower => true,
        GpuPreference::HighPerformance => thermal >= ThermalTier::Critical,
        GpuPreference::Auto => on_battery || thermal >= ThermalTier::Throttling,
    };

    if prefer_igpu {
        if let Some(d) = proven.iter().find(|d| d.is_integrated && d.drives_display) {
            return Some(d.gpu_index);
        }
        if let Some(d) = proven.iter().find(|d| d.is_integrated) {
            return Some(d.gpu_index);
        }
    } else {
        if let Some(d) = proven.iter().find(|d| !d.is_integrated && !d.sleeping) {
            return Some(d.gpu_index);
        }
        if let Some(d) = proven.iter().find(|d| !d.is_integrated) {
            return Some(d.gpu_index);
        }
    }
    proven
        .iter()
        .find(|d| d.drives_display)
        .or_else(|| proven.first())
        .map(|d| d.gpu_index)
}

/// Optional per-app quality override section `[apps."<app_id>"]`.
#[derive(Debug, Clone, Deserialize)]
struct RawAppGpuPolicy {
    #[serde(default)]
    target_smoothness: Option<String>,
    #[serde(default)]
    quality_bias: Option<String>,
}

/// Curia per-user GPU smoothness & quality policy (`/var/db/atrium/<user>/gpu-policy.toml`).
#[derive(Debug, Clone, Deserialize)]
struct RawGpuPolicy {
    #[serde(default)]
    target_smoothness: Option<String>,
    #[serde(default)]
    quality_bias: Option<String>,
    #[serde(default)]
    apps: BTreeMap<String, RawAppGpuPolicy>,
}

/// Validate a single path component username (`[a-zA-Z0-9._-]`, never `.` or `..`).
pub fn is_valid_username(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 64
        && user != "."
        && user != ".."
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate an Atrium app identifier token (`[a-zA-Z0-9._-]`, `1..=128` bytes).
pub fn is_valid_app_id(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.len() <= 128
        && app_id != "."
        && app_id != ".."
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Normalize an app identifier to the FreeBSD jail-name slug produced by
/// `portcullis-jail` (`sanitize_jaild_char`: ASCII lowercase, non-`[a-z0-9]` -> `'-'`).
pub fn sanitize_app_id_for_jail(app_id: &str) -> String {
    app_id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Extract the canonical app scope slug from a `portcullis-doors` jail name
/// (e.g. `app-org-atrium-ludus__p-work--run1` -> `Some("org-atrium-ludus")`,
/// `org.atrium.ludus` -> `Some("org.atrium.ludus")`).
pub fn app_id_from_jail_name(jail_name: &str) -> Option<&str> {
    let without_instance = jail_name.split("--").next()?;
    let without_persona = without_instance.split("__p-").next()?;
    let stripped = without_persona
        .strip_prefix("app-")
        .unwrap_or(without_persona);
    is_valid_app_id(stripped).then_some(stripped)
}

/// Parse a Curia `target_smoothness` token into microseconds (`0` = Match Display / VRR).
pub fn parse_target_smoothness(raw: &str) -> Option<u32> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "match_display" | "match" | "vrr" | "0" => Some(0),
        "60" => Some(16_667),
        "120" => Some(8_333),
        "battery" => Some(33_333),
        _ => None,
    }
}

/// Parse a Curia `quality_bias` token into wire bias (`0..=3`).
pub fn parse_quality_bias(raw: &str) -> Option<u8> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fidelity" | "0" => Some(0),
        "balanced" | "1" => Some(1),
        "responsive" | "2" => Some(2),
        "fixed" | "3" => Some(3),
        _ => None,
    }
}

/// Read `/var/db/atrium/<user>/gpu-policy.toml` using `O_NOFOLLOW`, `is_file()`,
/// and `<= 16 KiB` size bound. Missing or malformed files safely default to
/// `(Match Display / VRR = 0 us, Balanced = 1)` per spec §6.3.
pub fn load_user_target_budget(
    db_root: &Path,
    username: &str,
    thermal: ThermalTier,
) -> TargetBudget {
    load_user_target_budget_for_app(db_root, username, None, thermal)
}

/// Read `/var/db/atrium/<user>/gpu-policy.toml` and apply any valid per-app
/// `[apps."<app_id>"]` override (`<= MAX_POLICY_APPS` entries).
///
/// Matches exact `[apps."<app_id>"]` first; when `app_id` comes from a
/// sanitized FreeBSD jail name (`org-atrium-ludus`), falls back to a unique
/// sanitized match against `[apps."org.atrium.ludus"]` (failing closed to
/// global policy on ambiguity).
pub fn load_user_target_budget_for_app(
    db_root: &Path,
    username: &str,
    app_id: Option<&str>,
    thermal: ThermalTier,
) -> TargetBudget {
    let default = TargetBudget {
        target_frame_us: 0,
        quality_bias: 1,
        thermal_headroom_tier: thermal as u8,
    };
    if !is_valid_username(username) {
        return default;
    }
    let path = db_root.join(username).join("gpu-policy.toml");
    let Ok(bytes) = read_regular_nofollow(&path, MAX_POLICY_FILE_BYTES) else {
        return default;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return default;
    };
    let Ok(raw) = toml::from_str::<RawGpuPolicy>(text) else {
        return default;
    };
    if raw.apps.len() > MAX_POLICY_APPS {
        return default;
    }
    let mut target_frame_us = raw
        .target_smoothness
        .as_deref()
        .and_then(parse_target_smoothness)
        .unwrap_or(0);
    let mut quality_bias = raw
        .quality_bias
        .as_deref()
        .and_then(parse_quality_bias)
        .unwrap_or(1);

    if let Some(id) = app_id {
        if is_valid_app_id(id) {
            let matched = raw.apps.get(id).or_else(|| {
                let needle = sanitize_app_id_for_jail(id);
                let mut iter = raw
                    .apps
                    .iter()
                    .filter(|(k, _)| is_valid_app_id(k) && sanitize_app_id_for_jail(k) == needle)
                    .map(|(_, v)| v);
                let first = iter.next()?;
                if iter.next().is_some() {
                    // Ambiguous sanitized collision -> fail closed to global policy.
                    None
                } else {
                    Some(first)
                }
            });
            if let Some(ov) = matched {
                if let Some(us) = ov.target_smoothness.as_deref().and_then(parse_target_smoothness) {
                    target_frame_us = us;
                }
                if let Some(bias) = ov.quality_bias.as_deref().and_then(parse_quality_bias) {
                    quality_bias = bias;
                }
            }
        }
    }

    TargetBudget {
        target_frame_us,
        quality_bias,
        thermal_headroom_tier: thermal as u8,
    }
}

fn read_regular_nofollow(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    // SAFETY: `c_path` is NUL-terminated; `O_RDONLY | O_NOFOLLOW | O_CLOEXEC`
    // refuses symlinks on the final path component and never leaks across exec.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid newly opened descriptor owned by this scope.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "policy file not a bounded regular file",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "policy file grew past 16 KiB limit",
        ));
    }
    Ok(buf)
}

/// Atomically publish `/var/run/atrium/gpu-broker-status/drawing` (`0644`, spec §6.5).
pub fn write_drawing_status(status_dir: &Path, summary: &str) -> io::Result<()> {
    let tmp = status_dir.join(".drawing.tmp");
    let dst = status_dir.join("drawing");
    fs::write(&tmp, summary.as_bytes())?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
    fs::rename(&tmp, &dst)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_caps(family: u32, rev: u32, features: u32, vram: u64) -> Caps {
        Caps {
            isa_family: family,
            isa_revision: rev,
            isa_name: if family == ISA_AMD_RDNA4 {
                "gfx1201".into()
            } else {
                "gfx1036".into()
            },
            features,
            vram_bytes: vram,
            ..Default::default()
        }
    }

    #[test]
    fn proven_gpus_enforces_isolation_floor_and_allowlist() {
        let good_rdna2 = mk_caps(ISA_AMD_RDNA2, 0x1036, REQUIRED_ISOLATION_FEATURES, 512 << 20);
        assert!(is_gpu_proven(&good_rdna2));

        let good_rdna4 = mk_caps(ISA_AMD_RDNA4, 0x1201, REQUIRED_ISOLATION_FEATURES, 32 << 30);
        assert!(is_gpu_proven(&good_rdna4));

        // Missing FEAT_CACHE_ISOLATED fails closed.
        let unisolated = mk_caps(
            ISA_AMD_RDNA2,
            0x1036,
            FEAT_RESET_CHARGED | FEAT_ACCOUNT_PER_JAIL,
            512 << 20,
        );
        assert!(!is_gpu_proven(&unisolated));

        // Unknown ISA revision fails closed.
        let unknown = mk_caps(ISA_AMD_RDNA4, 0x9999, REQUIRED_ISOLATION_FEATURES, 8 << 30);
        assert!(!is_gpu_proven(&unknown));
    }

    #[test]
    fn abi_v3_security_floor_conjunction_with_proven_gpus() {
        // Full SEC_FLOOR_REQUIRED + PROVEN_GPUS passes even if legacy features_v1 is 0.
        let mut v3_ok = mk_caps(ISA_AMD_RDNA4, 0x1201, 0, 32 << 30);
        v3_ok.abi_major = 3;
        v3_ok.security_floor = Some(SEC_FLOOR_REQUIRED);
        assert!(is_gpu_proven(&v3_ok));

        // Missing any single bit of SEC_FLOOR_REQUIRED fails closed even with legacy features set.
        let mut v3_missing_bit = mk_caps(ISA_AMD_RDNA4, 0x1201, REQUIRED_ISOLATION_FEATURES, 32 << 30);
        v3_missing_bit.abi_major = 3;
        v3_missing_bit.security_floor = Some(SEC_FLOOR_REQUIRED & !atrium_gpu::amd::SEC_LEFTOVER_CLEAN);
        assert!(!is_gpu_proven(&v3_missing_bit));

        // ABI v3 driver that omits CAP_SECURITY_FLOOR fails closed even with legacy features set.
        let mut v3_missing_tlv = mk_caps(ISA_AMD_RDNA2, 0x1036, REQUIRED_ISOLATION_FEATURES, 512 << 20);
        v3_missing_tlv.abi_major = 3;
        v3_missing_tlv.security_floor = None;
        assert!(!is_gpu_proven(&v3_missing_tlv));

        // Full SEC_FLOOR_REQUIRED on a non-PROVEN_GPUS ISA fails closed (driver cannot bypass quarantine).
        let mut quarantined = mk_caps(ISA_AMD_RDNA4, 0x9999, REQUIRED_ISOLATION_FEATURES, 16 << 30);
        quarantined.abi_major = 3;
        quarantined.security_floor = Some(SEC_FLOOR_REQUIRED);
        assert!(!is_gpu_proven(&quarantined));
    }

    #[test]
    fn multi_gpu_placement_respects_preference_battery_and_thermal() {
        let igpu = DevicePolicyInfo::from_caps(
            0,
            &mk_caps(ISA_AMD_RDNA2, 0x1036, REQUIRED_ISOLATION_FEATURES, 512 << 20),
            true,
        );
        let dgpu = DevicePolicyInfo::from_caps(
            1,
            &mk_caps(ISA_AMD_RDNA4, 0x1201, REQUIRED_ISOLATION_FEATURES, 32 << 30),
            false,
        );
        let devs = [igpu, dgpu];

        assert_eq!(
            choose_app_gpu(&devs, GpuPreference::HighPerformance, false, ThermalTier::Nominal),
            Some(1)
        );
        assert_eq!(
            choose_app_gpu(&devs, GpuPreference::LowPower, false, ThermalTier::Nominal),
            Some(0)
        );
        assert_eq!(
            choose_app_gpu(&devs, GpuPreference::Auto, true, ThermalTier::Nominal),
            Some(0)
        );
        assert_eq!(
            choose_app_gpu(&devs, GpuPreference::Auto, false, ThermalTier::Throttling),
            Some(0)
        );
        assert_eq!(
            choose_app_gpu(&devs, GpuPreference::HighPerformance, false, ThermalTier::Critical),
            Some(0)
        );
    }

    #[test]
    fn per_user_policy_rejects_symlinks_traversal_and_oversized_files() {
        let base = std::env::temp_dir().join(format!("gpu-brokerd-pol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let user_dir = base.join("alice");
        fs::create_dir_all(&user_dir).expect("mkdir");
        fs::write(
            user_dir.join("gpu-policy.toml"),
            "target_smoothness = \"120\"\nquality_bias = \"responsive\"\n",
        )
        .expect("write");

        let b = load_user_target_budget(&base, "alice", ThermalTier::Warm);
        assert_eq!(b.target_frame_us, 8_333);
        assert_eq!(b.quality_bias, 2);
        assert_eq!(b.thermal_headroom_tier, ThermalTier::Warm as u8);

        // Path traversal rejected -> default.
        let bad = load_user_target_budget(&base, "../alice", ThermalTier::Nominal);
        assert_eq!(bad.target_frame_us, 0);
        assert_eq!(bad.quality_bias, 1);

        // Symlink rejected -> default.
        let bob_dir = base.join("bob");
        fs::create_dir_all(&bob_dir).expect("mkdir bob");
        std::os::unix::fs::symlink(
            user_dir.join("gpu-policy.toml"),
            bob_dir.join("gpu-policy.toml"),
        )
        .expect("symlink");
        let sym = load_user_target_budget(&base, "bob", ThermalTier::Nominal);
        assert_eq!(sym.target_frame_us, 0);
        assert_eq!(sym.quality_bias, 1);

        // Oversized (> 16 KiB) rejected -> default.
        let carol_dir = base.join("carol");
        fs::create_dir_all(&carol_dir).expect("mkdir carol");
        let huge = "a".repeat((MAX_POLICY_FILE_BYTES as usize) + 16);
        fs::write(carol_dir.join("gpu-policy.toml"), huge).expect("write huge");
        let over = load_user_target_budget(&base, "carol", ThermalTier::Nominal);
        assert_eq!(over.target_frame_us, 0);
        assert_eq!(over.quality_bias, 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn per_app_gpu_policy_overrides_and_cap_enforced() {
        let base =
            std::env::temp_dir().join(format!("gpu-brokerd-pol-apps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let user_dir = base.join("alice");
        fs::create_dir_all(&user_dir).expect("mkdir");
        fs::write(
            user_dir.join("gpu-policy.toml"),
            r#"target_smoothness = "match_display"
quality_bias = "balanced"

[apps."org.atrium.cad"]
quality_bias = "fixed"

[apps."org.atrium.racer"]
target_smoothness = "120"
quality_bias = "responsive"
"#,
        )
        .expect("write");

        // Global default (match_display + balanced).
        let g = load_user_target_budget(&base, "alice", ThermalTier::Nominal);
        assert_eq!(g.target_frame_us, 0);
        assert_eq!(g.quality_bias, 1);

        // Partial override inherits global target_smoothness, locks quality_bias = Fixed (3).
        let cad = load_user_target_budget_for_app(
            &base,
            "alice",
            Some("org.atrium.cad"),
            ThermalTier::Warm,
        );
        assert_eq!(cad.target_frame_us, 0);
        assert_eq!(cad.quality_bias, 3);
        assert_eq!(cad.thermal_headroom_tier, ThermalTier::Warm as u8);

        // Full override: 120 FPS (8_333 us) + Responsive (2).
        let racer = load_user_target_budget_for_app(
            &base,
            "alice",
            Some("org.atrium.racer"),
            ThermalTier::Throttling,
        );
        assert_eq!(racer.target_frame_us, 8_333);
        assert_eq!(racer.quality_bias, 2);
        assert_eq!(racer.thermal_headroom_tier, ThermalTier::Throttling as u8);

        // Invalid app_id token falls back to global (ignores override).
        let bad_id = load_user_target_budget_for_app(
            &base,
            "alice",
            Some("../org.atrium.cad"),
            ThermalTier::Nominal,
        );
        assert_eq!(bad_id.quality_bias, 1);

        // > MAX_POLICY_APPS sections fail closed to safe default.
        let mut bloated = String::from("target_smoothness = \"120\"\nquality_bias = \"fixed\"\n");
        for i in 0..=MAX_POLICY_APPS {
            bloated.push_str(&format!("[apps.a{i}]\nquality_bias = \"fixed\"\n"));
        }
        let bob_dir = base.join("bob");
        fs::create_dir_all(&bob_dir).expect("mkdir bob");
        fs::write(bob_dir.join("gpu-policy.toml"), bloated).expect("write bloated");
        let capped = load_user_target_budget_for_app(
            &base,
            "bob",
            Some("a0"),
            ThermalTier::Nominal,
        );
        assert_eq!(capped.target_frame_us, 0);
        assert_eq!(capped.quality_bias, 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn jail_name_app_id_extraction_and_sanitized_policy_lookup() {
        assert_eq!(
            app_id_from_jail_name("app-org-atrium-ludus--0"),
            Some("org-atrium-ludus")
        );
        assert_eq!(
            app_id_from_jail_name("app-org-atrium-ludus__p-work--run7"),
            Some("org-atrium-ludus")
        );
        assert_eq!(
            app_id_from_jail_name("org.atrium.cad"),
            Some("org.atrium.cad")
        );
        assert_eq!(app_id_from_jail_name("app-..--0"), None);
        assert_eq!(app_id_from_jail_name(""), None);

        let base = std::env::temp_dir().join(format!("gpu-brokerd-pol-jail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let user_dir = base.join("alice");
        fs::create_dir_all(&user_dir).expect("mkdir");
        fs::write(
            user_dir.join("gpu-policy.toml"),
            r#"target_smoothness = "60"
quality_bias = "balanced"

[apps."org.atrium.Ludus"]
target_smoothness = "120"
quality_bias = "responsive"

[apps."org.example.clash"]
quality_bias = "fixed"

[apps."org-example-clash"]
quality_bias = "fidelity"
"#,
        )
        .expect("write");

        // Sanitized jail name resolves uniquely to [apps."org.atrium.Ludus"].
        let slug = app_id_from_jail_name("app-org-atrium-ludus__p-work--run3");
        let b = load_user_target_budget_for_app(&base, "alice", slug, ThermalTier::Warm);
        assert_eq!(b.target_frame_us, 8_333);
        assert_eq!(b.quality_bias, 2);
        assert_eq!(b.thermal_headroom_tier, ThermalTier::Warm as u8);

        // Exact match wins even when another key shares the same sanitized slug.
        let exact = load_user_target_budget_for_app(
            &base,
            "alice",
            Some("org.example.clash"),
            ThermalTier::Nominal,
        );
        assert_eq!(exact.quality_bias, 3);

        // Ambiguous sanitized slug (no exact key, two keys sanitize to same slug) fails closed to global.
        let ambig = load_user_target_budget_for_app(
            &base,
            "alice",
            Some("org_example_clash"),
            ThermalTier::Nominal,
        );
        assert_eq!(ambig.target_frame_us, 16_667);
        assert_eq!(ambig.quality_bias, 1);

        let _ = fs::remove_dir_all(&base);
    }
}
