#![deny(clippy::undocumented_unsafe_blocks)]

pub mod boot_guard;
pub mod client;

use atrium_tpm::fde::{
    FdeHeader, FdeHwm, FdeKeySlot, FDE_SLOT_PASSPHRASE, FDE_SLOT_RECOVERY, FDE_SLOT_TPM2,
    FDE_SLOT_TPM_PIN_REQUIRED,
};
pub use boot_guard::{
    validate_single_component, write_boot_file_atomic_with_bak, BootMountOps, BootRwGuard,
    RealBootMountOps,
};
pub use client::{
    decode_hdr_reply, decode_import_reply, decode_rotate_recovery_reply, decode_status_reply,
    decode_update_hdr_mac_reply, validate_frame_len, ArcaFdeClient, FdeArcaStatus,
};

/// Decode an exact-length hexadecimal string into `[u8; N]`.
pub fn decode_hex_fixed<const N: usize>(s: &str) -> Result<[u8; N], String> {
    if s.len() != N * 2 {
        return Err(format!("expected {} hex chars, got {}", N * 2, s.len()));
    }
    let mut out = [0u8; N];
    let (chunks, _) = s.as_bytes().as_chunks::<2>();
    for (i, pair) in chunks.iter().enumerate() {
        let hs = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
        out[i] = u8::from_str_radix(hs, 16).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Parse an uncompressed SEC1 P-256 public key (`0x04 || x || y`, 65 bytes hex).
pub fn parse_sec1_pubkey_hex(hex: &str) -> Result<([u8; 32], [u8; 32]), String> {
    let b = decode_hex_fixed::<65>(hex)?;
    if b[0] != 0x04 {
        return Err("signer SEC1 pubkey must start with 0x04".into());
    }
    let mut x = [0u8; 32];
    let mut y = [0u8; 32];
    x.copy_from_slice(&b[1..33]);
    y.copy_from_slice(&b[33..65]);
    Ok((x, y))
}

/// Parse an encoded `boot.policy` blob and extract its 32-byte `(x, y)` signer coordinates.
pub fn parse_boot_policy_pubkey(bytes: &[u8]) -> Result<([u8; 32], [u8; 32]), String> {
    let pol =
        atrium_tpm::BootPolicy::decode(bytes).map_err(|e| format!("decode boot.policy: {e}"))?;
    if pol.boot_pubkey.x.len() != 32 || pol.boot_pubkey.y.len() != 32 {
        return Err("boot.policy pubkey coordinate length invalid".into());
    }
    let mut x = [0u8; 32];
    let mut y = [0u8; 32];
    x.copy_from_slice(&pol.boot_pubkey.x);
    y.copy_from_slice(&pol.boot_pubkey.y);
    Ok((x, y))
}

/// Human-readable slot kind summary for `atrium-fde status`.
pub fn slot_summary(s: &FdeKeySlot) -> &'static str {
    match s.slot_type {
        FDE_SLOT_PASSPHRASE => "passphrase",
        FDE_SLOT_TPM2 if (s.slot_flags & FDE_SLOT_TPM_PIN_REQUIRED) != 0 => "tpm-pin",
        FDE_SLOT_TPM2 => "tpm-sealed",
        FDE_SLOT_RECOVERY => "recovery",
        _ => "unknown",
    }
}

/// Validate `fde.hdr` and `fde.hwm` bytes before forwarding a `hwm-bump` request
/// to `arcad`: checks `ATRMFDE1` header structure, `ATRMHWM1` magic/version/length,
/// and matching `fde_key_id`.
pub fn parse_hwm_for_bump(hdr_raw: &[u8], hwm_raw: &[u8]) -> Result<FdeHwm, String> {
    let hdr = FdeHeader::decode(hdr_raw).map_err(|e| format!("decode fde.hdr: {e}"))?;
    let hwm = FdeHwm::decode_unverified(hwm_raw).map_err(|e| format!("decode fde.hwm: {e}"))?;
    if hdr.fde_key_id != hwm.fde_key_id {
        return Err("fde.hwm fde_key_id does not match fde.hdr".into());
    }
    Ok(hwm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_tpm::fde::{
        FdeVolumeEntry, FDE_HDR_ROOT_REQUIRED, FDE_HDR_VERSION, FDE_HWM_SIZE, FDE_HWM_VERSION,
        FDE_KDF_ARGON2ID, FDE_NV_HWM_INDEX, FDE_ROLE_ROOT, FDE_SUITE_XAES_256_GCM,
    };

    #[test]
    fn hex_and_sec1_pubkey_parsing_rejects_malformed() {
        assert_eq!(decode_hex_fixed::<2>("0aFf").unwrap(), [0x0A, 0xFF]);
        assert!(decode_hex_fixed::<2>("0aF").is_err());
        assert!(decode_hex_fixed::<2>("0aZZ").is_err());

        let mut good_hex = String::from("04");
        good_hex.push_str(&"11".repeat(32));
        good_hex.push_str(&"22".repeat(32));
        let (x, y) = parse_sec1_pubkey_hex(&good_hex).unwrap();
        assert_eq!(x, [0x11; 32]);
        assert_eq!(y, [0x22; 32]);

        let mut bad_prefix = String::from("02");
        bad_prefix.push_str(&"11".repeat(64));
        assert!(parse_sec1_pubkey_hex(&bad_prefix).is_err());
        assert!(parse_sec1_pubkey_hex("0411").is_err());
    }

    #[test]
    fn slot_summary_maps_all_variants() {
        let mk = |slot_type: u8, slot_flags: u16| FdeKeySlot {
            slot_type,
            kdf_alg: FDE_KDF_ARGON2ID,
            slot_flags,
            ..FdeKeySlot::default()
        };
        assert_eq!(slot_summary(&mk(FDE_SLOT_PASSPHRASE, 0)), "passphrase");
        assert_eq!(slot_summary(&mk(FDE_SLOT_TPM2, 0)), "tpm-sealed");
        assert_eq!(
            slot_summary(&mk(FDE_SLOT_TPM2, FDE_SLOT_TPM_PIN_REQUIRED)),
            "tpm-pin"
        );
        assert_eq!(slot_summary(&mk(FDE_SLOT_RECOVERY, 0)), "recovery");
        assert_eq!(slot_summary(&mk(99, 0)), "unknown");
    }

    #[test]
    fn hwm_bump_rejects_bad_magic_version_or_key_id_mismatch() {
        let key_id = [0x42; 16];
        let vol = FdeVolumeEntry::set_label(FDE_ROLE_ROOT, [0x11; 16], key_id, "atrium-root")
            .unwrap();
        let slot = FdeKeySlot {
            slot_type: FDE_SLOT_PASSPHRASE,
            kdf_alg: FDE_KDF_ARGON2ID,
            argon2_mem_kib: 16 * 1024,
            argon2_time: 1,
            argon2_lanes: 1,
            ..FdeKeySlot::default()
        };
        let mut hdr = FdeHeader {
            version: FDE_HDR_VERSION,
            flags: FDE_HDR_ROOT_REQUIRED,
            fde_key_id: key_id,
            fde_check: [0; 32],
            tpm_nv_index: FDE_NV_HWM_INDEX,
            enc_suite: FDE_SUITE_XAES_256_GCM,
            srk_pub_x: [0; 32],
            srk_pub_y: [0; 32],
            vols: vec![vol],
            slots: vec![slot],
            hdr_mac: [0; 32],
        };
        let hdr_raw = hdr.seal_and_encode(&[0x55; 32]).unwrap();
        let mut hwm = FdeHwm {
            version: FDE_HWM_VERSION,
            fde_key_id: key_id,
            nv_counter: 7,
            gen_root: 1,
            gen_root_a: 2,
            gen_root_b: 3,
            gen_data: 4,
            hwm_mac: [0; 32],
        };
        let hwm_raw = hwm.seal_and_encode(&[0x66; 32]);

        let parsed = parse_hwm_for_bump(&hdr_raw, &hwm_raw).unwrap();
        assert_eq!(parsed.nv_counter, 7);
        assert_eq!(parsed.gen_data, 4);

        // Positive control: bad HWM magic must be rejected (pre-fix raw slice ignored magic).
        let mut bad_magic = hwm_raw;
        bad_magic[0] = b'X';
        assert!(parse_hwm_for_bump(&hdr_raw, &bad_magic).is_err());

        // Bad HWM version must be rejected.
        let mut bad_ver = hwm_raw;
        bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
        assert!(parse_hwm_for_bump(&hdr_raw, &bad_ver).is_err());

        // Mismatched fde_key_id between hdr and hwm must be rejected.
        let mut bad_key = hwm_raw;
        bad_key[16] ^= 0xFF;
        assert!(parse_hwm_for_bump(&hdr_raw, &bad_key).is_err());

        // Wrong HWM length must be rejected.
        assert!(parse_hwm_for_bump(&hdr_raw, &[0u8; FDE_HWM_SIZE - 1]).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_validate_frame_len_bounds() {
        let n: usize = kani::any();
        let res = validate_frame_len(n);
        assert_eq!(res.is_ok(), (1..=65536).contains(&n));
    }

    #[kani::proof]
    fn prove_decode_import_reply_exact_21() {
        let len: usize = kani::any();
        kani::assume(len <= 24);
        let buf = [0u8; 24];
        assert_eq!(decode_import_reply(&buf[..len]).is_ok(), len == 21);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_validate_single_component_safety() {
        let raw: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in raw[..len] are ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        let ok = validate_single_component(s).is_ok();
        let expected = !s.is_empty()
            && s != "."
            && s != ".."
            && !s.contains('/')
            && !s.contains('\\')
            && !s.contains('\0');
        assert_eq!(ok, expected);
    }
}
