//! Host-side token & installation plan invariant validators (`docs/spec/conditor.md` §§3, 5).
//!
//! Every token handed to `gpart`, `pw`, `/etc/fstab`, `/etc/rc.conf`,
//! `/etc/atrium/hardware.toml`, or `/var/db/atrium/oobe-pending.toml` is
//! allowlist-validated here. Invalid input is refused rather than escaped.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

use crate::{
    BootLayout, DetectedOs, DiskInfo, FirmwareInfo, FirmwareKind, InstallPlan, PartitionStrategy,
    PlanValidation, PlanWarning, PlannedPartition, PlannedPartitionRole, ALIGNMENT_BYTES,
    BIOS_BOOT_PART_BYTES, BIOS_UFS_BOOT_BYTES, GPT_USABLE_OVERHEAD_BYTES, MBR_MAX_DISK_BYTES,
    MIN_ESP_NEW_BYTES, MIN_ESP_SHARED_FREE_BYTES, MIN_ROOT_BYTES,
};

/// Allowed persona colour tokens (`fresco_protocol::persona`).
pub const PERSONA_COLORS: &[&str] = &[
    "teal", "blue", "indigo", "violet", "rose", "amber", "emerald", "slate",
];

/// Check whether `dev` is a supported whole-disk node (excluding eMMC boot/rpmb).
pub fn is_supported_disk_node(dev: &str) -> bool {
    if check_dev_node(dev).is_err() {
        return false;
    }
    let alpha_len = dev.bytes().take_while(|b| b.is_ascii_lowercase()).count();
    let prefix = &dev[..alpha_len];
    matches!(prefix, "nda" | "nvd" | "ada" | "da" | "mmcsd" | "vtbd")
}

pub(crate) fn check_dev_node(dev: &str) -> Result<(), &'static str> {
    if dev.is_empty() || dev.len() > 32 {
        return Err("invalid device node length");
    }
    let bytes = dev.as_bytes();
    if bytes.windows(4).any(|w| w == b"boot" || w == b"rpmb") {
        return Err("excluded eMMC hardware partition");
    }
    let alpha_end = bytes.iter().take_while(|b| b.is_ascii_lowercase()).count();
    if alpha_end == 0 || alpha_end == bytes.len() {
        return Err("device node must match ^[a-z]+[0-9]+$");
    }
    if !bytes[alpha_end..].iter().all(|b| b.is_ascii_digit()) {
        return Err("device node must match ^[a-z]+[0-9]+$");
    }
    Ok(())
}

/// Validate a whole-disk device node: strictly `^[a-z]+[0-9]+$`, max 32 bytes.
pub fn validate_dev_node(dev: &str) -> Result<(), String> {
    check_dev_node(dev).map_err(|msg| format!("{msg}: '{dev}'"))
}

pub(crate) fn check_part_dev_node(dev: &str) -> Result<(), &'static str> {
    if dev.is_empty() || dev.len() > 40 {
        return Err("invalid partition device node length");
    }
    let bytes = dev.as_bytes();
    let alpha_end = bytes.iter().take_while(|b| b.is_ascii_lowercase()).count();
    if alpha_end == 0 {
        return Err("invalid partition device node");
    }
    let unit_end = alpha_end
        + bytes[alpha_end..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
    if unit_end == alpha_end || unit_end >= bytes.len() {
        return Err("invalid partition device node");
    }
    let suffix = &bytes[unit_end..];
    match suffix[0] {
        b'p' => {
            if suffix.len() < 2 || !suffix[1..].iter().all(|b| b.is_ascii_digit()) {
                return Err("invalid GPT partition suffix");
            }
            Ok(())
        }
        b's' => {
            let digits = suffix[1..].iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                return Err("invalid MBR slice suffix");
            }
            let tail = &suffix[1 + digits..];
            match tail {
                [] => Ok(()),
                [c] if (b'a'..=b'h').contains(c) => Ok(()),
                _ => Err("invalid bsdlabel partition suffix"),
            }
        }
        _ => Err("invalid partition device node"),
    }
}

/// Validate a partition device node: `^[a-z]+[0-9]+(p[0-9]+|s[0-9]+[a-h]?)$`.
pub fn validate_part_dev_node(dev: &str) -> Result<(), String> {
    check_part_dev_node(dev).map_err(|msg| format!("{msg}: '{dev}'"))
}

pub(crate) fn check_username(name: &str) -> Result<(), &'static str> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err("username must be 1..=32 characters");
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err("username must start with a lowercase ASCII letter");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err("username may contain only [a-z0-9_-]");
    }
    if matches!(
        name,
        "root"
            | "toor"
            | "daemon"
            | "operator"
            | "bin"
            | "tty"
            | "kmem"
            | "games"
            | "news"
            | "man"
            | "sshd"
            | "smmsp"
            | "mailnull"
            | "bind"
            | "unbound"
            | "proxy"
            | "authpf"
            | "www"
            | "nobody"
            | "ntpd"
            | "uucp"
            | "pop"
            | "auditdistd"
            | "hast"
            | "tests"
            | "admin"
    ) {
        return Err("username is reserved");
    }
    Ok(())
}

/// Validate a Unix username per `docs/spec/conditor.md` §6.2:
/// `^[a-z][a-z0-9_-]{0,31}$`, excluding reserved system account names.
pub fn validate_username(name: &str) -> Result<(), String> {
    match check_username(name) {
        Ok(()) => Ok(()),
        Err("username is reserved") => Err(format!("username '{name}' is reserved")),
        Err(msg) => Err(msg.into()),
    }
}

pub(crate) fn check_hostname(host: &str) -> Result<(), &'static str> {
    if host.is_empty() || host.len() > 63 {
        return Err("hostname must be 1..=63 characters");
    }
    for bytes in host.as_bytes().split(|&b| b == b'.') {
        if bytes.is_empty() || bytes.len() > 63 {
            return Err("hostname label must be 1..=63 characters");
        }
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return Err("hostname labels must start and end with [a-z0-9]");
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return Err("hostname may contain only lowercase [a-z0-9-] and dots");
        }
    }
    Ok(())
}

/// Validate an RFC 1123 hostname (lowercase ASCII labels separated by `.`).
pub fn validate_hostname(host: &str) -> Result<(), String> {
    check_hostname(host).map_err(str::to_owned)
}

pub(crate) fn check_timezone(tz: &str) -> Result<(), &'static str> {
    if tz.is_empty() || tz.len() > 64 {
        return Err("timezone must be 1..=64 characters");
    }
    let bytes = tz.as_bytes();
    if bytes[0] == b'/'
        || bytes[bytes.len() - 1] == b'/'
        || bytes.windows(2).any(|w| w == b".." || w == b"//")
    {
        return Err("invalid timezone path");
    }
    let mut part_count = 0usize;
    for pbytes in bytes.split(|&b| b == b'/') {
        part_count += 1;
        if part_count > 3 {
            return Err("timezone has too many segments");
        }
        if pbytes.is_empty() {
            return Err("empty timezone segment");
        }
        if !pbytes[0].is_ascii_alphabetic() {
            return Err("timezone segment must start with a letter");
        }
        if !pbytes.iter().all(|b| {
            b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'+'
        }) {
            return Err("invalid character in timezone");
        }
    }
    Ok(())
}

/// Validate an IANA timezone name (e.g. `UTC`, `America/Los_Angeles`, `Asia/Kolkata`).
pub fn validate_timezone(tz: &str) -> Result<(), String> {
    match check_timezone(tz) {
        Ok(()) => Ok(()),
        Err("timezone must be 1..=64 characters") => Err("timezone must be 1..=64 characters".into()),
        Err(msg) => Err(format!("{msg}: '{tz}'")),
    }
}

pub(crate) fn check_keymap(km: &str) -> Result<(), &'static str> {
    if km.is_empty() || km.len() > 32 {
        return Err("keymap must be 1..=32 characters");
    }
    let bytes = km.as_bytes();
    if bytes[0] == b'.' || bytes[0] == b'-' || bytes.windows(2).any(|w| w == b"..") {
        return Err("invalid keymap token");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
    {
        return Err("invalid character in keymap");
    }
    Ok(())
}

/// Validate a console/keyboard layout token (e.g. `us`, `us.dvorak`, `de.kbd`).
pub fn validate_keymap(km: &str) -> Result<(), String> {
    match check_keymap(km) {
        Ok(()) => Ok(()),
        Err("keymap must be 1..=32 characters") => Err("keymap must be 1..=32 characters".into()),
        Err(msg) => Err(format!("{msg}: '{km}'")),
    }
}

pub(crate) fn check_persona_name(name: &str) -> Result<(), &'static str> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err("persona name must be 1..=32 characters");
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err("persona name must start with a lowercase ASCII letter");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err("persona name may contain only [a-z0-9-]");
    }
    if matches!(name, "personal" | "portal" | "vpn") {
        return Err("persona name is reserved");
    }
    Ok(())
}

/// Validate a user-chosen persona name (`portcullis-peer::valid_person_persona` rules).
pub fn validate_persona_name(name: &str) -> Result<(), String> {
    match check_persona_name(name) {
        Ok(()) => Ok(()),
        Err("persona name is reserved") => Err(format!("persona name '{name}' is reserved")),
        Err(msg) => Err(msg.into()),
    }
}

pub(crate) fn is_persona_color(color: &str) -> bool {
    matches!(
        color,
        "teal" | "blue" | "indigo" | "violet" | "rose" | "amber" | "emerald" | "slate"
    )
}

/// Validate one of the 8 Atrium persona colour tokens.
pub fn validate_color_token(color: &str) -> Result<(), String> {
    if is_persona_color(color) {
        Ok(())
    } else {
        Err(format!("unsupported persona color token: '{color}'"))
    }
}

pub(crate) fn check_payload_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() || path.len() > 256 || !path.starts_with('/') {
        return Err("payload path must be absolute (1..=256 bytes)");
    }
    let bytes = path.as_bytes();
    if bytes.windows(2).any(|w| w == b".." || w == b"//") {
        return Err("payload path must not contain '..' or '//'");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'/' | b'.' | b'_' | b'-'))
    {
        return Err("payload path contains disallowed character");
    }
    Ok(())
}

/// Validate a payload directory path (absolute, no `..`, safe characters).
pub fn validate_payload_path(path: &str) -> Result<(), String> {
    check_payload_path(path).map_err(|msg| format!("{msg}: '{path}'"))
}

pub(crate) fn check_gpt_label(lbl: &str) -> Result<(), &'static str> {
    let bytes = lbl.as_bytes();
    if bytes.is_empty() || bytes.len() > 36 {
        return Err("GPT label must be 1..=36 ASCII characters");
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("GPT label must start with [A-Za-z0-9] (no leading dash/dot)");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
    {
        return Err("GPT label may contain only [A-Za-z0-9._-]");
    }
    Ok(())
}

/// Validate a GPT partition label handed to `gpart add -l` and `/dev/gpt/<label>`:
/// strictly `^[A-Za-z0-9][A-Za-z0-9._-]{0,35}$` (no leading dash, no whitespace/newlines).
pub fn validate_gpt_label(lbl: &str) -> Result<(), String> {
    check_gpt_label(lbl).map_err(|msg| format!("{msg}: '{lbl}'"))
}

pub(crate) fn check_full_name(name: &str) -> Result<(), &'static str> {
    if name.len() > 128 {
        return Err("full name exceeds 128 bytes");
    }
    if name
        .chars()
        .any(|c| c.is_control() || c == '"' || c == '\\')
    {
        return Err("full name must not contain control characters, quotes, or backslashes");
    }
    Ok(())
}

/// Validate a sanitized display name (no control characters, quotes, or backslashes; <= 128 bytes).
pub fn validate_full_name(name: &str) -> Result<(), String> {
    check_full_name(name).map_err(str::to_owned)
}

/// Compute the deterministic SHA-256 hash of a canonical [`InstallPlan`].
pub fn compute_plan_hash(plan: &InstallPlan) -> Result<[u8; 32], String> {
    let encoded =
        postcard::to_stdvec(plan).map_err(|e| format!("failed to canonicalize plan: {e}"))?;
    let mut h = Sha256::new();
    h.update(b"atrium/conditor/plan/v1\0");
    h.update(&encoded);
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

fn align_up(v: u64, align: u64) -> Option<u64> {
    let rem = v % align;
    if rem == 0 {
        Some(v)
    } else {
        v.checked_add(align - rem)
    }
}

fn align_down(v: u64, align: u64) -> u64 {
    v - (v % align)
}

fn ranges_overlap(a_start: u64, a_size: u64, b_start: u64, b_size: u64) -> bool {
    let a_end = a_start.saturating_add(a_size);
    let b_end = b_start.saturating_add(b_size);
    a_start < b_end && b_start < a_end
}

/// Compute `(avail, slot_size, data_size)` for the 5-partition UEFI A/B GuidedErase layout.
/// Returns `Err(avail)` if the disk lacks space for two 4 GiB root slots and 4 GiB `/var`.
pub(crate) fn compute_guided_uefi_ab_sizes(
    usable_end: u64,
    slots_start: u64,
    backing_bytes: u64,
) -> Result<(u64, u64, u64), u64> {
    let avail = usable_end
        .saturating_sub(slots_start)
        .saturating_sub(backing_bytes);
    let cap = 16 * 1024 * 1024 * 1024_u64;
    let slot_size = align_down(avail / 4, ALIGNMENT_BYTES)
        .max(MIN_ROOT_BYTES)
        .min(cap);
    let data_size = avail.saturating_sub(slot_size.saturating_mul(2));
    if avail < MIN_ROOT_BYTES.saturating_mul(3) || data_size < MIN_ROOT_BYTES {
        Err(avail)
    } else {
        Ok((avail, slot_size, data_size))
    }
}

/// Check that a dual-boot allocation does not overflow `u64` and fits in `free_regions`.
pub(crate) fn check_dual_boot_free_fit(
    offset_bytes: u64,
    size_bytes: u64,
    free_regions: &[crate::FreeRegion],
) -> Result<u64, &'static str> {
    let alloc_end = offset_bytes
        .checked_add(size_bytes)
        .ok_or("dual-boot allocation offset + size overflows")?;
    let fits_free = free_regions.iter().any(|r| {
        offset_bytes >= r.offset_bytes
            && r.offset_bytes
                .checked_add(r.size_bytes)
                .is_some_and(|r_end| alloc_end <= r_end)
    });
    if !fits_free {
        return Err("dual-boot allocation does not fit inside an unallocated free region");
    }
    Ok(alloc_end)
}

fn short_label_suffix(plan_hash: &[u8; 32]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        plan_hash[0], plan_hash[1], plan_hash[2], plan_hash[3]
    )
}

/// Validate an [`InstallPlan`] against live disk inventory and firmware state.
///
/// Pure function: writes nothing to disk. Enforces every invariant from
/// `docs/spec/conditor.md` §§3 and 5:
/// - Refuses blocked disks (live media, active mount, active swap, imported zpool).
/// - Enforces 1 MiB alignment, `>= 512 MiB` for new ESPs, `>= 4 GiB` Tessera root.
/// - Never formats or wipes an existing ESP containing `\EFI\Microsoft\Boot`.
/// - Enforces `atrium_zram` as sole swap (never plain disk swap) and `dumpdev="NO"`.
/// - Enforces BIOS+MBR `<= 2 TiB` and `<= 4` primary partitions.
pub fn validate_plan_invariants(
    plan: &InstallPlan,
    disk: &DiskInfo,
    firmware: &FirmwareInfo,
) -> PlanValidation {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut layout_preview = Vec::new();
    let mut destructive_targets = Vec::new();

    let plan_hash = match compute_plan_hash(plan) {
        Ok(h) => h,
        Err(e) => {
            errors.push(e);
            [0u8; 32]
        }
    };
    let suffix = short_label_suffix(&plan_hash);
    let mut root_gpt_label = format!("atrium-{suffix}");
    let mut boot_gpt_label = None;
    let mut root_b_gpt_label = None;
    let mut data_gpt_label = None;
    let mut preserves_microsoft_efi = true;

    // 1. Validate disk identity & hard-block checks.
    if let Err(e) = validate_dev_node(&plan.target_disk.dev_node) {
        errors.push(e);
    } else if !is_supported_disk_node(&plan.target_disk.dev_node) {
        errors.push(format!(
            "unsupported target disk '{}'",
            plan.target_disk.dev_node
        ));
    }

    if plan.target_disk != disk.identity {
        errors.push(format!(
            "target disk identity mismatch for '{}' (topology changed or stale plan)",
            plan.target_disk.dev_node
        ));
    }

    if let Some(reason) = &disk.blocked_reason {
        errors.push(format!(
            "target disk '{}' is blocked: {:?}",
            disk.identity.dev_node, reason
        ));
    }
    if disk.partitions.iter().any(|p| p.mounted_at.is_some()) {
        errors.push(format!(
            "target disk '{}' has active mounted partition(s)",
            disk.identity.dev_node
        ));
    }
    if disk.partitions.iter().any(|p| p.active_swap) {
        errors.push(format!(
            "target disk '{}' has active swap partition(s)",
            disk.identity.dev_node
        ));
    }

    // 2. Validate account & config tokens.
    if let Err(e) = validate_username(&plan.account.username) {
        errors.push(e);
    }
    if let Err(e) = validate_full_name(&plan.account.full_name) {
        errors.push(e);
    }
    if let Err(e) = validate_hostname(&plan.account.hostname) {
        errors.push(e);
    }
    if let Err(e) = validate_timezone(&plan.account.timezone) {
        errors.push(e);
    }
    if let Err(e) = validate_keymap(&plan.account.keymap) {
        errors.push(e);
    }
    if let Some(wp) = &plan.account.work_persona {
        if let Err(e) = validate_persona_name(&wp.name) {
            errors.push(e);
        }
        if let Err(e) = validate_color_token(&wp.color_token) {
            errors.push(e);
        }
    }
    if let Some(src) = &plan.payload_source {
        if let Err(e) = validate_payload_path(src) {
            errors.push(e);
        }
    }

    // Optional GELI zram backing checks.
    let backing_bytes = plan.zram_geli_backing_bytes.unwrap_or(0);
    if backing_bytes > 0 {
        if backing_bytes % ALIGNMENT_BYTES != 0 {
            errors.push("zram GELI backing partition size must be 1 MiB aligned".into());
        }
        if backing_bytes < 256 * 1024 * 1024 {
            errors.push("zram GELI backing partition must be at least 256 MiB".into());
        }
    }

    // 3. Sector-size & existing-OS warnings.
    if disk.identity.logical_sector_size == 4096 {
        warnings.push(PlanWarning {
            code: "4KN_DRIVE".into(),
            message: "4Kn native sector disk detected; new ESP sized >= 512 MiB to satisfy FAT32 65,525-cluster minimum".into(),
        });
    }

    let mut has_bitlocker = false;
    let mut has_dirty_ntfs = false;
    let mut existing_ms_esp_dev: Option<String> = None;
    for part in &disk.partitions {
        match &part.detected_os {
            DetectedOs::Windows {
                bitlocker,
                fast_startup_dirty,
            } => {
                if *bitlocker {
                    has_bitlocker = true;
                }
                if *fast_startup_dirty {
                    has_dirty_ntfs = true;
                }
            }
            DetectedOs::EfiSystemPartition {
                has_microsoft_boot: true,
                ..
            } => {
                existing_ms_esp_dev = Some(part.dev_node.clone());
            }
            _ => {}
        }
    }

    if has_bitlocker {
        warnings.push(PlanWarning {
            code: "BITLOCKER_DETECTED".into(),
            message: "BitLocker volume detected on disk; ensure your BitLocker recovery key is saved before continuing".into(),
        });
    }
    if has_dirty_ntfs {
        warnings.push(PlanWarning {
            code: "WINDOWS_FAST_STARTUP".into(),
            message: "Dirty/hibernated NTFS detected (Windows Fast Startup); shut down Windows cleanly before dual-booting".into(),
        });
    }

    // 4. Strategy-specific layout computation & invariant checks.
    let boot_layout = match &plan.strategy {
        PartitionStrategy::GuidedErase { boot_layout } => *boot_layout,
        PartitionStrategy::DualBootAlongside { .. } => BootLayout::UefiGpt,
        PartitionStrategy::Custom { boot_layout, .. } => *boot_layout,
    };

    // Firmware compatibility advisories / checks.
    match (firmware.boot_method, boot_layout) {
        (FirmwareKind::Bios, BootLayout::UefiGpt) => {
            warnings.push(PlanWarning {
                code: "FIRMWARE_MISMATCH".into(),
                message: "Machine booted in Legacy BIOS mode, but UEFI GPT layout was requested; efibootmgr cannot register NVRAM entries from BIOS".into(),
            });
        }
        (FirmwareKind::Uefi, BootLayout::BiosGpt { .. } | BootLayout::BiosMbr) => {
            warnings.push(PlanWarning {
                code: "FIRMWARE_MISMATCH".into(),
                message: "Machine booted in UEFI mode, but a Legacy BIOS layout was requested".into(),
            });
        }
        _ => {}
    }

    let disk_size = disk.identity.size_bytes;
    let usable_end = align_down(
        disk_size.saturating_sub(ALIGNMENT_BYTES),
        ALIGNMENT_BYTES,
    );

    let required_confirmation;

    match &plan.strategy {
        PartitionStrategy::GuidedErase { boot_layout } => {
            destructive_targets.push(format!(
                "{} ({}, serial {})",
                disk.identity.dev_node, disk.identity.model, disk.identity.serial
            ));
            required_confirmation = format!("ERASE {}", disk.identity.dev_node);

            if existing_ms_esp_dev.is_some() {
                preserves_microsoft_efi = false;
                warnings.push(PlanWarning {
                    code: "ERASE_WINDOWS_ESP".into(),
                    message: "Guided Erase wipes the entire disk including an existing Windows EFI System Partition".into(),
                });
            }

            if disk_size < GPT_USABLE_OVERHEAD_BYTES.saturating_add(MIN_ROOT_BYTES) {
                errors.push(format!(
                    "disk '{}' ({} bytes) is smaller than minimum Atrium installation size",
                    disk.identity.dev_node, disk_size
                ));
            } else {
                match boot_layout {
                    BootLayout::UefiGpt if plan.enable_ab_roots => {
                        let esp_offset = ALIGNMENT_BYTES;
                        let esp_size = MIN_ESP_NEW_BYTES;
                        let ufs_boot_offset = esp_offset + esp_size;
                        let ufs_boot_size = BIOS_UFS_BOOT_BYTES;
                        let slots_start = ufs_boot_offset + ufs_boot_size;
                        match compute_guided_uefi_ab_sizes(usable_end, slots_start, backing_bytes) {
                            Err(avail) => {
                                errors.push(format!(
                                    "insufficient space for A/B Tessera roots + /var data ({} bytes available, {} required)",
                                    avail,
                                    MIN_ROOT_BYTES.saturating_mul(3)
                                ));
                            }
                            Ok((_, slot_size, data_size)) => {
                            let ra_lbl = format!("atrium-root-a-{suffix}");
                            let rb_lbl = format!("atrium-root-b-{suffix}");
                            let b_lbl = format!("atrium-boot-{suffix}");
                            let d_lbl = format!("atrium-data-{suffix}");
                            root_gpt_label = ra_lbl.clone();
                            boot_gpt_label = Some(b_lbl.clone());
                            root_b_gpt_label = Some(rb_lbl.clone());
                            data_gpt_label = Some(d_lbl.clone());

                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::EfiSystem { format: true },
                                label: Some(format!("atrium-efi-{suffix}")),
                                offset_bytes: esp_offset,
                                size_bytes: esp_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::UfsBoot,
                                label: Some(b_lbl),
                                offset_bytes: ufs_boot_offset,
                                size_bytes: ufs_boot_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::TesseraRoot,
                                label: Some(ra_lbl),
                                offset_bytes: slots_start,
                                size_bytes: slot_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::TesseraRootB,
                                label: Some(rb_lbl),
                                offset_bytes: slots_start + slot_size,
                                size_bytes: slot_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::TesseraData,
                                label: Some(d_lbl),
                                offset_bytes: slots_start + slot_size * 2,
                                size_bytes: data_size,
                                existing_dev: None,
                            });
                            if backing_bytes > 0 {
                                layout_preview.push(PlannedPartition {
                                    role: PlannedPartitionRole::ZramBackingGeli,
                                    label: Some(format!("atrium-zram-{suffix}")),
                                    offset_bytes: slots_start + slot_size * 2 + data_size,
                                    size_bytes: backing_bytes,
                                    existing_dev: None,
                                });
                            }
                            }
                        }
                    }
                    BootLayout::UefiGpt => {
                        let b_lbl = format!("atrium-boot-{suffix}");
                        boot_gpt_label = Some(b_lbl.clone());
                        let esp_offset = ALIGNMENT_BYTES;
                        let esp_size = MIN_ESP_NEW_BYTES;
                        let ufs_boot_offset = esp_offset + esp_size;
                        let ufs_boot_size = BIOS_UFS_BOOT_BYTES;
                        let root_offset = ufs_boot_offset + ufs_boot_size;
                        let root_size = usable_end
                            .saturating_sub(root_offset)
                            .saturating_sub(backing_bytes);
                        if root_size < MIN_ROOT_BYTES {
                            errors.push(format!(
                                "insufficient space for Tessera root ({} bytes available, {} required)",
                                root_size, MIN_ROOT_BYTES
                            ));
                        } else {
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::EfiSystem { format: true },
                                label: Some(format!("atrium-efi-{suffix}")),
                                offset_bytes: esp_offset,
                                size_bytes: esp_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::UfsBoot,
                                label: Some(b_lbl),
                                offset_bytes: ufs_boot_offset,
                                size_bytes: ufs_boot_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::TesseraRoot,
                                label: Some(root_gpt_label.clone()),
                                offset_bytes: root_offset,
                                size_bytes: root_size,
                                existing_dev: None,
                            });
                            if backing_bytes > 0 {
                                layout_preview.push(PlannedPartition {
                                    role: PlannedPartitionRole::ZramBackingGeli,
                                    label: Some(format!("atrium-zram-{suffix}")),
                                    offset_bytes: root_offset + root_size,
                                    size_bytes: backing_bytes,
                                    existing_dev: None,
                                });
                            }
                        }
                    }
                    BootLayout::BiosGpt { .. } => {
                        let b_label = format!("atrium-boot-{suffix}");
                        boot_gpt_label = Some(b_label.clone());
                        // 512 KiB freebsd-boot at 1 MiB, then 512 MiB UFS /boot at 2 MiB (1 MiB aligned), then Tessera root.
                        let bootcode_offset = ALIGNMENT_BYTES;
                        let bootcode_size = BIOS_BOOT_PART_BYTES;
                        let ufs_boot_offset = 2 * ALIGNMENT_BYTES;
                        let ufs_boot_size = BIOS_UFS_BOOT_BYTES;
                        let root_offset = ufs_boot_offset + ufs_boot_size;
                        let root_size = usable_end
                            .saturating_sub(root_offset)
                            .saturating_sub(backing_bytes);
                        if root_size < MIN_ROOT_BYTES {
                            errors.push(format!(
                                "insufficient space for BIOS+GPT Tessera root ({} bytes available, {} required)",
                                root_size, MIN_ROOT_BYTES
                            ));
                        } else {
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::BiosBoot,
                                label: Some(format!("atrium-gptboot-{suffix}")),
                                offset_bytes: bootcode_offset,
                                size_bytes: bootcode_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::UfsBoot,
                                label: Some(b_label),
                                offset_bytes: ufs_boot_offset,
                                size_bytes: ufs_boot_size,
                                existing_dev: None,
                            });
                            layout_preview.push(PlannedPartition {
                                role: PlannedPartitionRole::TesseraRoot,
                                label: Some(root_gpt_label.clone()),
                                offset_bytes: root_offset,
                                size_bytes: root_size,
                                existing_dev: None,
                            });
                            if backing_bytes > 0 {
                                layout_preview.push(PlannedPartition {
                                    role: PlannedPartitionRole::ZramBackingGeli,
                                    label: Some(format!("atrium-zram-{suffix}")),
                                    offset_bytes: root_offset + root_size,
                                    size_bytes: backing_bytes,
                                    existing_dev: None,
                                });
                            }
                        }
                    }
                    BootLayout::BiosMbr => {
                        if disk_size > MBR_MAX_DISK_BYTES {
                            errors.push(format!(
                                "MBR partition table cannot address disk '{}' larger than 2 TiB",
                                disk.identity.dev_node
                            ));
                        } else {
                            let ufs_boot_offset = ALIGNMENT_BYTES;
                            let ufs_boot_size = BIOS_UFS_BOOT_BYTES;
                            let root_offset = ufs_boot_offset + ufs_boot_size;
                            let root_size = usable_end
                                .saturating_sub(root_offset)
                                .saturating_sub(backing_bytes);
                            if root_size < MIN_ROOT_BYTES {
                                errors.push(format!(
                                    "insufficient space for BIOS+MBR Tessera root ({} bytes available, {} required)",
                                    root_size, MIN_ROOT_BYTES
                                ));
                            } else {
                                layout_preview.push(PlannedPartition {
                                    role: PlannedPartitionRole::UfsBoot,
                                    label: Some(format!("{}s1a", disk.identity.dev_node)),
                                    offset_bytes: ufs_boot_offset,
                                    size_bytes: ufs_boot_size,
                                    existing_dev: None,
                                });
                                layout_preview.push(PlannedPartition {
                                    role: PlannedPartitionRole::TesseraRoot,
                                    label: Some(format!("{}s1d", disk.identity.dev_node)),
                                    offset_bytes: root_offset,
                                    size_bytes: root_size,
                                    existing_dev: None,
                                });
                                if backing_bytes > 0 {
                                    layout_preview.push(PlannedPartition {
                                        role: PlannedPartitionRole::ZramBackingGeli,
                                        label: Some(format!("{}s1b", disk.identity.dev_node)),
                                        offset_bytes: root_offset + root_size,
                                        size_bytes: backing_bytes,
                                        existing_dev: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        PartitionStrategy::DualBootAlongside {
            existing_esp_dev,
            offset_bytes,
            size_bytes,
            ..
        } => {
            required_confirmation = format!("INSTALL {}", disk.identity.dev_node);
            if let Err(e) = validate_part_dev_node(existing_esp_dev) {
                errors.push(format!("invalid existing ESP device: {e}"));
            }
            let esp_part = disk
                .partitions
                .iter()
                .find(|p| p.dev_node == *existing_esp_dev);
            match esp_part {
                Some(p) => match &p.detected_os {
                    DetectedOs::EfiSystemPartition {
                        free_bytes,
                        has_microsoft_boot,
                        ..
                    } => {
                        if let Some(free) = free_bytes {
                            if *free < MIN_ESP_SHARED_FREE_BYTES {
                                errors.push(format!(
                                    "existing ESP '{}' has only {} MiB free (minimum 32 MiB required)",
                                    p.dev_node,
                                    free / (1024 * 1024)
                                ));
                            }
                        }
                        if *has_microsoft_boot {
                            preserves_microsoft_efi = true;
                        }
                    }
                    _ => errors.push(format!(
                        "partition '{}' is not an EFI System Partition",
                        p.dev_node
                    )),
                },
                None => errors.push(format!(
                    "existing ESP '{}' not found on disk '{}'",
                    existing_esp_dev, disk.identity.dev_node
                )),
            }

            if *offset_bytes % ALIGNMENT_BYTES != 0 || *size_bytes % ALIGNMENT_BYTES != 0 {
                errors.push("dual-boot partition offset and size must be 1 MiB aligned".into());
            }
            if *size_bytes < MIN_ROOT_BYTES.saturating_add(backing_bytes) {
                errors.push(format!(
                    "dual-boot allocation ({} bytes) smaller than minimum root + backing",
                    size_bytes
                ));
            }
            if let Err(msg) = check_dual_boot_free_fit(*offset_bytes, *size_bytes, &disk.free_regions)
            {
                errors.push(msg.into());
            }
            for p in &disk.partitions {
                if ranges_overlap(*offset_bytes, *size_bytes, p.offset_bytes, p.size_bytes) {
                    errors.push(format!(
                        "dual-boot allocation overlaps existing partition '{}'",
                        p.dev_node
                    ));
                }
            }

            // Build preview preserving all existing partitions + reused untouched ESP + new Tessera root.
            for p in &disk.partitions {
                if p.dev_node == *existing_esp_dev {
                    layout_preview.push(PlannedPartition {
                        role: PlannedPartitionRole::EfiSystem { format: false },
                        label: p.label.clone(),
                        offset_bytes: p.offset_bytes,
                        size_bytes: p.size_bytes,
                        existing_dev: Some(p.dev_node.clone()),
                    });
                } else {
                    layout_preview.push(PlannedPartition {
                        role: PlannedPartitionRole::PreserveExisting,
                        label: p.label.clone(),
                        offset_bytes: p.offset_bytes,
                        size_bytes: p.size_bytes,
                        existing_dev: Some(p.dev_node.clone()),
                    });
                }
            }
            let root_size = size_bytes.saturating_sub(backing_bytes);
            layout_preview.push(PlannedPartition {
                role: PlannedPartitionRole::TesseraRoot,
                label: Some(root_gpt_label.clone()),
                offset_bytes: *offset_bytes,
                size_bytes: root_size,
                existing_dev: None,
            });
            if backing_bytes > 0 {
                layout_preview.push(PlannedPartition {
                    role: PlannedPartitionRole::ZramBackingGeli,
                    label: Some(format!("atrium-zram-{suffix}")),
                    offset_bytes: offset_bytes.saturating_add(root_size),
                    size_bytes: backing_bytes,
                    existing_dev: None,
                });
            }
            layout_preview.sort_by_key(|p| p.offset_bytes);
        }

        PartitionStrategy::Custom {
            boot_layout,
            partitions,
        } => {
            required_confirmation = format!("ERASE {}", disk.identity.dev_node);
            if partitions.is_empty() {
                errors.push("custom partition layout must not be empty".into());
            }
            if matches!(boot_layout, BootLayout::BiosMbr) {
                errors.push(
                    "custom partitioning is supported only for GPT layouts (UefiGpt / BiosGpt); use GuidedErase for Legacy BIOS+MBR"
                        .into(),
                );
            }

            let mut root_count = 0usize;
            let mut esp_count = 0usize;
            let mut bios_boot_count = 0usize;
            let mut ufs_boot_count = 0usize;
            let mut seen_labels: BTreeSet<String> = BTreeSet::new();

            let mut sorted: Vec<&PlannedPartition> = partitions.iter().collect();
            sorted.sort_by_key(|p| p.offset_bytes);

            for (idx, p) in sorted.iter().enumerate() {
                if let Some(lbl) = &p.label {
                    if let Err(e) = validate_gpt_label(lbl) {
                        errors.push(format!("custom partition #{idx} invalid label: {e}"));
                    } else if !seen_labels.insert(lbl.clone()) {
                        errors.push(format!(
                            "custom partition #{idx} duplicates GPT label '{lbl}'"
                        ));
                    }
                }
                if p.size_bytes == 0 {
                    errors.push(format!("custom partition #{idx} has zero size"));
                }
                let end = match p.offset_bytes.checked_add(p.size_bytes) {
                    Some(e) => e,
                    None => {
                        errors.push(format!("custom partition #{idx} offset+size overflows"));
                        continue;
                    }
                };
                if end > disk_size {
                    errors.push(format!(
                        "custom partition #{idx} exceeds disk size ({end} > {disk_size})"
                    ));
                }
                // Alignment checks: 1 MiB for all new partitions except BiosBoot (4 KiB aligned).
                if !matches!(p.role, PlannedPartitionRole::PreserveExisting) {
                    match p.role {
                        PlannedPartitionRole::BiosBoot => {
                            if p.offset_bytes % 4096 != 0 || p.size_bytes < BIOS_BOOT_PART_BYTES {
                                errors.push(
                                    "BIOS boot partition must be 4 KiB aligned and >= 512 KiB"
                                        .into(),
                                );
                            }
                        }
                        _ => {
                            if p.offset_bytes % ALIGNMENT_BYTES != 0 {
                                errors.push(format!(
                                    "custom partition #{idx} offset ({}) is not 1 MiB aligned",
                                    p.offset_bytes
                                ));
                            }
                            if p.size_bytes % ALIGNMENT_BYTES != 0 {
                                errors.push(format!(
                                    "custom partition #{idx} size ({}) is not 1 MiB aligned",
                                    p.size_bytes
                                ));
                            }
                        }
                    }
                }
                if idx > 0 {
                    let prev = sorted[idx - 1];
                    if ranges_overlap(prev.offset_bytes, prev.size_bytes, p.offset_bytes, p.size_bytes) {
                        errors.push(format!(
                            "custom partitions #{} and #{} overlap",
                            idx - 1,
                            idx
                        ));
                    }
                }

                match &p.role {
                    PlannedPartitionRole::EfiSystem { format } => {
                        esp_count += 1;
                        if *format {
                            if p.size_bytes < MIN_ESP_NEW_BYTES {
                                errors.push(format!(
                                    "new formatted ESP must be >= 512 MiB (got {} MiB)",
                                    p.size_bytes / (1024 * 1024)
                                ));
                            }
                            // Hard rule: never wipe an existing Windows \EFI\Microsoft\Boot ESP in Custom mode.
                            for existing in &disk.partitions {
                                if matches!(
                                    existing.detected_os,
                                    DetectedOs::EfiSystemPartition {
                                        has_microsoft_boot: true,
                                        ..
                                    }
                                ) && (p.existing_dev.as_deref() == Some(existing.dev_node.as_str())
                                    || ranges_overlap(
                                        p.offset_bytes,
                                        p.size_bytes,
                                        existing.offset_bytes,
                                        existing.size_bytes,
                                    ))
                                {
                                    preserves_microsoft_efi = false;
                                    errors.push(format!(
                                        "refusing to format existing Windows EFI System Partition '{}' containing \\EFI\\Microsoft\\Boot",
                                        existing.dev_node
                                    ));
                                }
                            }
                        } else if let Some(dev) = &p.existing_dev {
                            if let Err(e) = validate_part_dev_node(dev) {
                                errors.push(format!("invalid existing ESP device '{dev}': {e}"));
                            }
                        }
                    }
                    PlannedPartitionRole::BiosBoot => {
                        bios_boot_count += 1;
                    }
                    PlannedPartitionRole::UfsBoot => {
                        ufs_boot_count += 1;
                        if p.size_bytes < BIOS_UFS_BOOT_BYTES {
                            errors.push("BIOS UFS /boot partition must be >= 512 MiB".into());
                        }
                        boot_gpt_label = Some(
                            p.label
                                .clone()
                                .unwrap_or_else(|| format!("atrium-boot-{suffix}")),
                        );
                    }
                    PlannedPartitionRole::TesseraRoot => {
                        root_count += 1;
                        if p.size_bytes < MIN_ROOT_BYTES {
                            errors.push(format!(
                                "Tessera root partition must be >= 4 GiB (got {} MiB)",
                                p.size_bytes / (1024 * 1024)
                            ));
                        }
                        if let Some(lbl) = &p.label {
                            if validate_gpt_label(lbl).is_ok() {
                                root_gpt_label = lbl.clone();
                            }
                        }
                    }
                    PlannedPartitionRole::TesseraRootB => {
                        if p.size_bytes < MIN_ROOT_BYTES {
                            errors.push(format!(
                                "Tessera Slot B root partition must be >= 4 GiB (got {} MiB)",
                                p.size_bytes / (1024 * 1024)
                            ));
                        }
                        if let Some(lbl) = &p.label {
                            if validate_gpt_label(lbl).is_ok() {
                                root_b_gpt_label = Some(lbl.clone());
                            }
                        }
                    }
                    PlannedPartitionRole::TesseraData => {
                        if p.size_bytes < MIN_ROOT_BYTES {
                            errors.push(format!(
                                "Tessera /var data partition must be >= 4 GiB (got {} MiB)",
                                p.size_bytes / (1024 * 1024)
                            ));
                        }
                        if let Some(lbl) = &p.label {
                            if validate_gpt_label(lbl).is_ok() {
                                data_gpt_label = Some(lbl.clone());
                            }
                        }
                    }
                    PlannedPartitionRole::ZramBackingGeli => {
                        if p.size_bytes < 256 * 1024 * 1024 {
                            errors.push("zram GELI backing partition must be >= 256 MiB".into());
                        }
                    }
                    PlannedPartitionRole::PreserveExisting => {}
                }

                if !matches!(
                    p.role,
                    PlannedPartitionRole::PreserveExisting
                        | PlannedPartitionRole::EfiSystem { format: false }
                ) {
                    destructive_targets.push(format!(
                        "{} [{:?} @ {} MiB..{} MiB]",
                        disk.identity.dev_node,
                        p.role,
                        p.offset_bytes / (1024 * 1024),
                        end / (1024 * 1024)
                    ));
                }
            }

            if root_count != 1 {
                errors.push(format!(
                    "custom layout must contain exactly 1 TesseraRoot partition (found {root_count})"
                ));
            }
            match boot_layout {
                BootLayout::UefiGpt => {
                    if esp_count != 1 {
                        errors.push(format!(
                            "UEFI custom layout must contain exactly 1 EfiSystem partition (found {esp_count})"
                        ));
                    }
                }
                BootLayout::BiosGpt { .. } => {
                    if bios_boot_count != 1 {
                        errors.push(
                            "BIOS+GPT custom layout must contain exactly 1 BiosBoot partition"
                                .into(),
                        );
                    }
                    if ufs_boot_count != 1 {
                        errors.push(
                            "BIOS+GPT custom layout must contain exactly 1 UfsBoot (/boot) partition"
                                .into(),
                        );
                    }
                }
                BootLayout::BiosMbr => {
                    if ufs_boot_count != 1 {
                        errors.push(
                            "BIOS+MBR custom layout must contain exactly 1 UfsBoot (/boot) partition"
                                .into(),
                        );
                    }
                }
            }

            layout_preview = sorted.into_iter().cloned().collect();
        }
    }

    // Validate FDE configuration if requested.
    if let Some(fde) = &plan.fde {
        match fde.mode {
            crate::FdeMode::None => {}
            crate::FdeMode::TpmUnattended | crate::FdeMode::TpmPin | crate::FdeMode::Passphrase => {
                if !matches!(fde.enc_suite, 1 | 2) {
                    errors.push(format!("unsupported FDE cipher suite {}", fde.enc_suite));
                }
                let has_ufs_boot = layout_preview
                    .iter()
                    .any(|p| p.role == PlannedPartitionRole::UfsBoot);
                if !has_ufs_boot && !matches!(boot_layout, BootLayout::BiosMbr) {
                    errors.push("Tessera FDE requires a dedicated UfsBoot (/boot) partition".into());
                }
                match fde.mode {
                    crate::FdeMode::TpmPin => {
                        let plen = fde.pin.as_deref().map(str::len).unwrap_or(0);
                        if !(4..=64).contains(&plen) {
                            errors.push("FDE TPM Boot PIN must be 4..=64 bytes".into());
                        }
                    }
                    crate::FdeMode::Passphrase => {
                        let plen = fde.passphrase.as_deref().map(str::len).unwrap_or(0);
                        if !(8..=256).contains(&plen) {
                            errors.push("FDE passphrase must be 8..=256 bytes".into());
                        }
                    }
                    crate::FdeMode::TpmUnattended | crate::FdeMode::None => {}
                }
            }
        }
    }

    // Align-up helper sanity check (keeps utility exercised).
    debug_assert_eq!(align_up(1, ALIGNMENT_BYTES), Some(ALIGNMENT_BYTES));

    PlanValidation {
        valid: errors.is_empty(),
        boot_layout,
        root_gpt_label,
        boot_gpt_label,
        root_b_gpt_label,
        data_gpt_label,
        layout_preview,
        destructive_targets,
        warnings,
        errors,
        plan_hash,
        required_confirmation,
        preserves_microsoft_efi,
        zram_only_swap: true,
        dumpdev_disabled: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        default_enable_ab_roots_for_disk, BlockReason, DiskIdentity, FreeRegion, PartitionInfo,
        PartitionTableKind, UserAccountConfig, WorkPersonaConfig, MIN_AB_ROOTS_DISK_BYTES,
    };

    fn sample_identity(dev: &str, size_gib: u64, logical_sector: u32) -> DiskIdentity {
        DiskIdentity {
            dev_node: dev.into(),
            bus_path: "pci0:1:0:0".into(),
            model: "NVMe Test SSD".into(),
            serial: "SN-TEST-001".into(),
            wwn_or_eui64: Some("eui.0025388a01000001".into()),
            size_bytes: size_gib * 1024 * 1024 * 1024,
            logical_sector_size: logical_sector,
            physical_sector_size: 4096,
            generation: 1,
        }
    }

    fn sample_account() -> UserAccountConfig {
        UserAccountConfig {
            username: "alice".into(),
            full_name: "Alice Example".into(),
            hostname: "atrium-box".into(),
            timezone: "America/Los_Angeles".into(),
            keymap: "us".into(),
            use_24h_clock: true,
            work_persona: Some(WorkPersonaConfig {
                name: "work".into(),
                color_token: "indigo".into(),
            }),
            enable_scratch_workspace: true,
        }
    }

    fn uefi_fw() -> FirmwareInfo {
        FirmwareInfo {
            boot_method: FirmwareKind::Uefi,
            secure_boot: false,
            setup_mode: true,
        }
    }

    #[test]
    fn token_validators_accept_valid_and_reject_hostile() {
        assert!(validate_username("alice").is_ok());
        assert!(validate_username("a_user-1").is_ok());
        assert!(validate_username("root").is_err());
        assert!(validate_username("_installer").is_err());
        assert!(validate_username("Alice").is_err());
        assert!(validate_username("alice;rm -rf /").is_err());

        assert!(validate_hostname("atrium-desktop").is_ok());
        assert!(validate_hostname("node1.local").is_ok());
        assert!(validate_hostname("-bad").is_err());
        assert!(validate_hostname("bad_host").is_err());
        assert!(validate_hostname("UPPER").is_err());

        assert!(validate_timezone("UTC").is_ok());
        assert!(validate_timezone("America/Los_Angeles").is_ok());
        assert!(validate_timezone("America/Argentina/Buenos_Aires").is_ok());
        assert!(validate_timezone("../etc/passwd").is_err());
        assert!(validate_timezone("/UTC").is_err());

        assert!(validate_dev_node("nda0").is_ok());
        assert!(is_supported_disk_node("nda0"));
        assert!(is_supported_disk_node("vtbd0"));
        assert!(!is_supported_disk_node("mmcsd0boot0"));
        assert!(!is_supported_disk_node("mmcsd0rpmb"));
        assert!(validate_dev_node("nda0;reboot").is_err());
    }

    #[test]
    fn guided_erase_uefi_4kn_sizes_esp_512mib_and_warns() {
        let id = sample_identity("nda0", 64, 4096);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Empty,
            partitions: vec![],
            free_regions: vec![FreeRegion {
                offset_bytes: ALIGNMENT_BYTES,
                size_bytes: id.size_bytes - 2 * ALIGNMENT_BYTES,
            }],
            blocked_reason: None,
            is_removable: false,
        };
        let plan = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
            account: sample_account(),
            enable_gpu_trial: true,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(v.valid, "errors: {:?}", v.errors);
        assert_eq!(v.required_confirmation, "ERASE nda0");
        assert!(v.zram_only_swap);
        assert!(v.dumpdev_disabled);
        assert!(v.warnings.iter().any(|w| w.code == "4KN_DRIVE"));
        assert_eq!(v.layout_preview.len(), 3);
        assert_eq!(
            v.layout_preview[0].role,
            PlannedPartitionRole::EfiSystem { format: true }
        );
        assert!(v.layout_preview[0].size_bytes >= MIN_ESP_NEW_BYTES);
        assert_eq!(v.layout_preview[0].offset_bytes % ALIGNMENT_BYTES, 0);
        assert_eq!(v.layout_preview[1].role, PlannedPartitionRole::UfsBoot);
        assert_eq!(v.layout_preview[1].size_bytes, BIOS_UFS_BOOT_BYTES);
        assert_eq!(v.layout_preview[2].role, PlannedPartitionRole::TesseraRoot);
        assert_eq!(v.layout_preview[2].offset_bytes % ALIGNMENT_BYTES, 0);
    }

    #[test]
    fn blocked_live_media_disk_is_hard_refused() {
        let id = sample_identity("da0", 16, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Gpt,
            partitions: vec![],
            free_regions: vec![],
            blocked_reason: Some(BlockReason::LiveMedia),
            is_removable: true,
        };
        let plan = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(!v.valid);
        assert!(v.errors.iter().any(|e| e.contains("blocked")));
    }

    #[test]
    fn dual_boot_preserves_windows_esp_and_detects_bitlocker() {
        let gib = 1024 * 1024 * 1024u64;
        let id = sample_identity("nda0", 128, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Gpt,
            partitions: vec![
                PartitionInfo {
                    index: 1,
                    dev_node: "nda0p1".into(),
                    label: Some("EFI".into()),
                    part_type: "efi".into(),
                    offset_bytes: ALIGNMENT_BYTES,
                    size_bytes: 260 * 1024 * 1024,
                    detected_os: DetectedOs::EfiSystemPartition {
                        has_microsoft_boot: true,
                        has_atrium_boot: false,
                        has_freebsd_boot: false,
                        free_bytes: Some(128 * 1024 * 1024),
                    },
                    mounted_at: None,
                    active_swap: false,
                },
                PartitionInfo {
                    index: 2,
                    dev_node: "nda0p2".into(),
                    label: Some("Windows".into()),
                    part_type: "ms-basic-data".into(),
                    offset_bytes: 512 * 1024 * 1024,
                    size_bytes: 60 * gib,
                    detected_os: DetectedOs::Windows {
                        bitlocker: true,
                        fast_startup_dirty: false,
                    },
                    mounted_at: None,
                    active_swap: false,
                },
            ],
            free_regions: vec![FreeRegion {
                offset_bytes: 61 * gib,
                size_bytes: 66 * gib,
            }],
            blocked_reason: None,
            is_removable: false,
        };
        let plan = InstallPlan {
            target_disk: id.clone(),
            strategy: PartitionStrategy::DualBootAlongside {
                existing_esp_dev: "nda0p1".into(),
                offset_bytes: 61 * gib,
                size_bytes: 64 * gib,
                preserve_boot_order: true,
                boot_next_once: true,
            },
            account: sample_account(),
            enable_gpu_trial: true,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(v.valid, "errors: {:?}", v.errors);
        assert!(v.preserves_microsoft_efi);
        assert!(v.warnings.iter().any(|w| w.code == "BITLOCKER_DETECTED"));
        assert!(v
            .layout_preview
            .iter()
            .any(|p| p.role == PlannedPartitionRole::EfiSystem { format: false }));

        // Custom layout trying to format the Windows ESP must be hard refused!
        let hostile_custom = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::Custom {
                boot_layout: BootLayout::UefiGpt,
                partitions: vec![
                    PlannedPartition {
                        role: PlannedPartitionRole::EfiSystem { format: true },
                        label: Some("esp".into()),
                        offset_bytes: ALIGNMENT_BYTES,
                        size_bytes: MIN_ESP_NEW_BYTES,
                        existing_dev: Some("nda0p1".into()),
                    },
                    PlannedPartition {
                        role: PlannedPartitionRole::TesseraRoot,
                        label: Some("root".into()),
                        offset_bytes: 61 * gib,
                        size_bytes: 64 * gib,
                        existing_dev: None,
                    },
                ],
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let vh = validate_plan_invariants(&hostile_custom, &disk, &uefi_fw());
        assert!(!vh.valid);
        assert!(vh
            .errors
            .iter()
            .any(|e| e.contains("refusing to format existing Windows EFI")));
    }

    #[test]
    fn bios_gpt_and_bios_mbr_plans_enforce_limits() {
        let bios_fw = FirmwareInfo {
            boot_method: FirmwareKind::Bios,
            secure_boot: false,
            setup_mode: false,
        };
        let id = sample_identity("ada0", 32, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Empty,
            partitions: vec![],
            free_regions: vec![],
            blocked_reason: None,
            is_removable: false,
        };
        let gpt_plan = InstallPlan {
            target_disk: id.clone(),
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::BiosGpt {
                    set_active_pmbr: true,
                },
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v_gpt = validate_plan_invariants(&gpt_plan, &disk, &bios_fw);
        assert!(v_gpt.valid, "errors: {:?}", v_gpt.errors);
        assert_eq!(v_gpt.layout_preview.len(), 3);
        assert_eq!(v_gpt.layout_preview[0].role, PlannedPartitionRole::BiosBoot);
        assert_eq!(v_gpt.layout_preview[0].size_bytes, BIOS_BOOT_PART_BYTES);
        assert_eq!(v_gpt.layout_preview[1].role, PlannedPartitionRole::UfsBoot);
        assert_eq!(v_gpt.layout_preview[1].size_bytes, BIOS_UFS_BOOT_BYTES);
        assert_eq!(
            v_gpt.layout_preview[2].role,
            PlannedPartitionRole::TesseraRoot
        );

        let mbr_plan = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::BiosMbr,
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v_mbr = validate_plan_invariants(&mbr_plan, &disk, &bios_fw);
        assert!(v_mbr.valid, "errors: {:?}", v_mbr.errors);
        assert_eq!(v_mbr.layout_preview.len(), 2);

        // > 2 TiB disk rejected on MBR
        let huge_id = sample_identity("ada1", 3072, 512);
        let huge_disk = DiskInfo {
            identity: huge_id.clone(),
            table_kind: PartitionTableKind::Empty,
            partitions: vec![],
            free_regions: vec![],
            blocked_reason: None,
            is_removable: false,
        };
        let huge_mbr = InstallPlan {
            target_disk: huge_id,
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::BiosMbr,
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v_huge = validate_plan_invariants(&huge_mbr, &huge_disk, &bios_fw);
        assert!(!v_huge.valid);
        assert!(v_huge.errors.iter().any(|e| e.contains("2 TiB")));
    }

    #[test]
    fn custom_gpt_labels_reject_injection_duplicates_and_propagate_root_label() {
        let gib = 1024 * 1024 * 1024u64;
        let id = sample_identity("nda0", 64, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Empty,
            partitions: vec![],
            free_regions: vec![FreeRegion {
                offset_bytes: ALIGNMENT_BYTES,
                size_bytes: 63 * gib,
            }],
            blocked_reason: None,
            is_removable: false,
        };

        // Injection via newline or leading dash must be rejected
        for bad_label in ["-l evil", "bad\n/dev/ada0 / ufs rw 0 0", "has space", ""] {
            assert!(validate_gpt_label(bad_label).is_err());
            let bad_plan = InstallPlan {
                target_disk: id.clone(),
                strategy: PartitionStrategy::Custom {
                    boot_layout: BootLayout::UefiGpt,
                    partitions: vec![
                        PlannedPartition {
                            role: PlannedPartitionRole::EfiSystem { format: true },
                            label: Some("efi-part".into()),
                            offset_bytes: ALIGNMENT_BYTES,
                            size_bytes: MIN_ESP_NEW_BYTES,
                            existing_dev: None,
                        },
                        PlannedPartition {
                            role: PlannedPartitionRole::TesseraRoot,
                            label: Some(bad_label.into()),
                            offset_bytes: ALIGNMENT_BYTES + MIN_ESP_NEW_BYTES,
                            size_bytes: 32 * gib,
                            existing_dev: None,
                        },
                    ],
                },
                account: sample_account(),
                enable_gpu_trial: false,
                zram_geli_backing_bytes: None,
                payload_source: None,
                enable_ab_roots: false,
                fde: None,
            };
            let v = validate_plan_invariants(&bad_plan, &disk, &uefi_fw());
            assert!(!v.valid, "label {bad_label:?} should fail validation");
        }

        // Duplicate labels rejected
        let dup_plan = InstallPlan {
            target_disk: id.clone(),
            strategy: PartitionStrategy::Custom {
                boot_layout: BootLayout::UefiGpt,
                partitions: vec![
                    PlannedPartition {
                        role: PlannedPartitionRole::EfiSystem { format: true },
                        label: Some("same-label".into()),
                        offset_bytes: ALIGNMENT_BYTES,
                        size_bytes: MIN_ESP_NEW_BYTES,
                        existing_dev: None,
                    },
                    PlannedPartition {
                        role: PlannedPartitionRole::TesseraRoot,
                        label: Some("same-label".into()),
                        offset_bytes: ALIGNMENT_BYTES + MIN_ESP_NEW_BYTES,
                        size_bytes: 32 * gib,
                        existing_dev: None,
                    },
                ],
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let vd = validate_plan_invariants(&dup_plan, &disk, &uefi_fw());
        assert!(!vd.valid);
        assert!(vd.errors.iter().any(|e| e.contains("duplicates GPT label")));

        // Valid custom TesseraRoot label propagates into root_gpt_label
        let ok_plan = InstallPlan {
            target_disk: id.clone(),
            strategy: PartitionStrategy::Custom {
                boot_layout: BootLayout::UefiGpt,
                partitions: vec![
                    PlannedPartition {
                        role: PlannedPartitionRole::EfiSystem { format: true },
                        label: Some("atrium-efi-custom".into()),
                        offset_bytes: ALIGNMENT_BYTES,
                        size_bytes: MIN_ESP_NEW_BYTES,
                        existing_dev: None,
                    },
                    PlannedPartition {
                        role: PlannedPartitionRole::TesseraRoot,
                        label: Some("atrium-root-custom".into()),
                        offset_bytes: ALIGNMENT_BYTES + MIN_ESP_NEW_BYTES,
                        size_bytes: 32 * gib,
                        existing_dev: None,
                    },
                ],
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let vok = validate_plan_invariants(&ok_plan, &disk, &uefi_fw());
        assert!(vok.valid, "errors: {:?}", vok.errors);
        assert_eq!(vok.root_gpt_label, "atrium-root-custom");

        // Custom + BiosMbr rejected cleanly
        let mbr_custom = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::Custom {
                boot_layout: BootLayout::BiosMbr,
                partitions: vec![
                    PlannedPartition {
                        role: PlannedPartitionRole::UfsBoot,
                        label: None,
                        offset_bytes: ALIGNMENT_BYTES,
                        size_bytes: BIOS_UFS_BOOT_BYTES,
                        existing_dev: None,
                    },
                    PlannedPartition {
                        role: PlannedPartitionRole::TesseraRoot,
                        label: None,
                        offset_bytes: ALIGNMENT_BYTES + BIOS_UFS_BOOT_BYTES,
                        size_bytes: 32 * gib,
                        existing_dev: None,
                    },
                ],
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let vm = validate_plan_invariants(&mbr_custom, &disk, &uefi_fw());
        assert!(!vm.valid);
        assert!(vm.errors.iter().any(|e| e.contains("GPT layouts")));
    }

    #[test]
    fn guided_uefi_ab_roots_lays_out_five_partitions() {
        let id = sample_identity("nda0", 64, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Empty,
            partitions: vec![],
            free_regions: vec![FreeRegion {
                offset_bytes: ALIGNMENT_BYTES,
                size_bytes: id.size_bytes - 2 * ALIGNMENT_BYTES,
            }],
            blocked_reason: None,
            is_removable: false,
        };
        let plan = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
            account: sample_account(),
            enable_gpu_trial: true,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: true,
            fde: None,
        };
        let v = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(v.valid, "errors: {:?}", v.errors);
        assert_eq!(v.layout_preview.len(), 5);
        assert_eq!(
            v.layout_preview.iter().map(|p| &p.role).collect::<Vec<_>>(),
            vec![
                &PlannedPartitionRole::EfiSystem { format: true },
                &PlannedPartitionRole::UfsBoot,
                &PlannedPartitionRole::TesseraRoot,
                &PlannedPartitionRole::TesseraRootB,
                &PlannedPartitionRole::TesseraData,
            ]
        );
        assert!(v.root_gpt_label.starts_with("atrium-root-a-"));
        assert!(v.root_b_gpt_label.as_deref().unwrap().starts_with("atrium-root-b-"));
        assert!(v.boot_gpt_label.as_deref().unwrap().starts_with("atrium-boot-"));
        assert!(v.data_gpt_label.as_deref().unwrap().starts_with("atrium-data-"));
    }

    #[test]
    fn fde_plan_validation_enforces_pin_passphrase_and_ufs_boot() {
        let id = sample_identity("nda0", 64, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Empty,
            partitions: vec![],
            free_regions: vec![],
            blocked_reason: None,
            is_removable: false,
        };
        let mut plan = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: None,
            payload_source: None,
            enable_ab_roots: true,
            fde: Some(crate::FdePlan {
                mode: crate::FdeMode::Passphrase,
                enc_suite: 1,
                passphrase: Some("too-sht".into()),
                pin: None,
                require_root_fde: true,
                enable_data_fde: true,
            }),
        };
        let bad_pw = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(!bad_pw.valid);

        plan.fde.as_mut().unwrap().passphrase = Some("good-strong-passphrase".into());
        let ok_pw = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(ok_pw.valid, "errors: {:?}", ok_pw.errors);

        let dbg = format!("{:?}", plan.fde);
        assert!(!dbg.contains("good-strong-passphrase"));
    }

    #[test]
    fn default_enable_ab_roots_respects_layout_and_disk_size() {
        let gib = 1024 * 1024 * 1024_u64;
        assert!(default_enable_ab_roots_for_disk(
            BootLayout::UefiGpt,
            64 * gib,
            None
        ));
        assert!(default_enable_ab_roots_for_disk(
            BootLayout::UefiGpt,
            MIN_AB_ROOTS_DISK_BYTES,
            None
        ));
        assert!(!default_enable_ab_roots_for_disk(
            BootLayout::UefiGpt,
            MIN_AB_ROOTS_DISK_BYTES - 1,
            None
        ));
        assert!(!default_enable_ab_roots_for_disk(
            BootLayout::UefiGpt,
            6 * gib,
            None
        ));
        assert!(!default_enable_ab_roots_for_disk(
            BootLayout::UefiGpt,
            MIN_AB_ROOTS_DISK_BYTES,
            Some(1024)
        ));
        assert!(!default_enable_ab_roots_for_disk(
            BootLayout::BiosGpt {
                set_active_pmbr: false
            },
            64 * gib,
            None
        ));
        assert!(!default_enable_ab_roots_for_disk(
            BootLayout::BiosMbr,
            64 * gib,
            None
        ));
    }

    #[test]
    fn dual_boot_overflowing_offset_plus_size_is_rejected_without_panic() {
        let id = sample_identity("nda0", 128, 512);
        let disk = DiskInfo {
            identity: id.clone(),
            table_kind: PartitionTableKind::Gpt,
            partitions: vec![PartitionInfo {
                index: 1,
                dev_node: "nda0p1".into(),
                label: Some("EFI".into()),
                part_type: "efi".into(),
                offset_bytes: ALIGNMENT_BYTES,
                size_bytes: 260 * 1024 * 1024,
                detected_os: DetectedOs::EfiSystemPartition {
                    has_microsoft_boot: true,
                    has_atrium_boot: false,
                    has_freebsd_boot: false,
                    free_bytes: Some(128 * 1024 * 1024),
                },
                mounted_at: None,
                active_swap: false,
            }],
            free_regions: vec![FreeRegion {
                offset_bytes: 0,
                size_bytes: u64::MAX,
            }],
            blocked_reason: None,
            is_removable: false,
        };
        let aligned_near_max = align_down(u64::MAX, ALIGNMENT_BYTES);
        let plan = InstallPlan {
            target_disk: id,
            strategy: PartitionStrategy::DualBootAlongside {
                existing_esp_dev: "nda0p1".into(),
                offset_bytes: aligned_near_max,
                size_bytes: 16 * 1024 * 1024 * 1024,
                preserve_boot_order: true,
                boot_next_once: true,
            },
            account: sample_account(),
            enable_gpu_trial: false,
            zram_geli_backing_bytes: Some(512 * 1024 * 1024),
            payload_source: None,
            enable_ab_roots: false,
            fde: None,
        };
        let v = validate_plan_invariants(&plan, &disk, &uefi_fw());
        assert!(!v.valid);
        assert!(v.errors.iter().any(|e| e.contains("overflows")));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::{default_enable_ab_roots_for_disk, FreeRegion};

    #[kani::proof]
    fn prove_align_and_overlap_no_panic() {
        let v: u64 = kani::any();
        let d = align_down(v, ALIGNMENT_BYTES);
        assert!(d <= v && d % ALIGNMENT_BYTES == 0);
        if let Some(u) = align_up(v, ALIGNMENT_BYTES) {
            assert!(u >= v && u % ALIGNMENT_BYTES == 0);
        }

        let a_start: u64 = kani::any();
        let a_size: u64 = kani::any();
        let b_start: u64 = kani::any();
        let b_size: u64 = kani::any();
        assert_eq!(
            ranges_overlap(a_start, a_size, b_start, b_size),
            ranges_overlap(b_start, b_size, a_start, a_size)
        );

        let ab_uefi = default_enable_ab_roots_for_disk(BootLayout::UefiGpt, v, Some(a_size));
        if ab_uefi {
            assert!(v >= crate::MIN_AB_ROOTS_DISK_BYTES);
        }
        assert!(!default_enable_ab_roots_for_disk(BootLayout::BiosMbr, v, None));
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_dev_node_validator_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            let dev_ok = check_dev_node(s).is_ok();
            if is_supported_disk_node(s) {
                assert!(dev_ok);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_part_dev_node_validator_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_part_dev_node(s).is_ok() {
                assert!(!s.is_empty() && s.len() <= 40);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_username_validator_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_username(s).is_ok() {
                assert!(!s.is_empty() && s.len() <= 32);
                assert!(s.as_bytes()[0].is_ascii_lowercase());
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_persona_and_color_validators_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_persona_name(s).is_ok() {
                assert!(!s.is_empty() && s.len() <= 32);
                assert!(s != "personal" && s != "portal" && s != "vpn");
            }
            let _ = is_persona_color(s);
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_hostname_validator_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_hostname(s).is_ok() {
                assert!(!s.is_empty() && s.len() <= 63);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_gpt_label_and_full_name_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_gpt_label(s).is_ok() {
                assert!(!s.is_empty() && s.len() <= 36);
                assert!(s.as_bytes()[0].is_ascii_alphanumeric());
            }
            if check_full_name(s).is_ok() {
                assert!(s.len() <= 128);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_timezone_validator_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_timezone(s).is_ok() {
                assert!(!s.is_empty());
                assert!(!s.as_bytes().windows(2).any(|w| w == b".." || w == b"//"));
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_keymap_and_payload_path_no_panic() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Ok(s) = std::str::from_utf8(&raw[..len]) {
            if check_keymap(s).is_ok() {
                assert!(!s.is_empty() && !s.starts_with('.') && !s.starts_with('-'));
            }
            if check_payload_path(s).is_ok() {
                assert!(s.starts_with('/'));
                assert!(!s.as_bytes().windows(2).any(|w| w == b".." || w == b"//"));
            }
        }
    }

    #[kani::proof]
    fn prove_guided_erase_layout_arithmetic() {
        let disk_size: u64 = kani::any();
        let backing_bytes: u64 = kani::any();
        let usable_end = align_down(disk_size.saturating_sub(ALIGNMENT_BYTES), ALIGNMENT_BYTES);
        let slots_start = ALIGNMENT_BYTES + MIN_ESP_NEW_BYTES + BIOS_UFS_BOOT_BYTES;

        if let Ok((avail, slot_size, data_size)) =
            compute_guided_uefi_ab_sizes(usable_end, slots_start, backing_bytes)
        {
            assert!(avail >= MIN_ROOT_BYTES * 3);
            assert!(slot_size >= MIN_ROOT_BYTES);
            assert!(slot_size <= 16 * 1024 * 1024 * 1024);
            assert_eq!(slot_size % ALIGNMENT_BYTES, 0);
            assert!(data_size >= MIN_ROOT_BYTES);
            let total_slots = slot_size.checked_mul(2).and_then(|s| s.checked_add(data_size));
            assert_eq!(total_slots, Some(avail));
            let end = slots_start.checked_add(avail).and_then(|e| e.checked_add(backing_bytes));
            assert!(end.is_some_and(|e| e <= usable_end && e <= disk_size));
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_dual_boot_bounds_and_overflow() {
        let offset_bytes: u64 = kani::any();
        let size_bytes: u64 = kani::any();
        let free_off: u64 = kani::any();
        let free_sz: u64 = kani::any();
        let regions = [FreeRegion {
            offset_bytes: free_off,
            size_bytes: free_sz,
        }];

        match check_dual_boot_free_fit(offset_bytes, size_bytes, &regions) {
            Ok(alloc_end) => {
                assert_eq!(offset_bytes.checked_add(size_bytes), Some(alloc_end));
                assert!(offset_bytes >= free_off);
                let free_end = free_off.checked_add(free_sz);
                assert!(free_end.is_some_and(|e| alloc_end <= e));
            }
            Err(_) => {
                let valid_fit = offset_bytes.checked_add(size_bytes).is_some_and(|end| {
                    offset_bytes >= free_off
                        && free_off.checked_add(free_sz).is_some_and(|r_end| end <= r_end)
                });
                assert!(!valid_fit);
            }
        }
    }
}
