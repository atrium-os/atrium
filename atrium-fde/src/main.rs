//! `atrium-fde` CLI (`docs/spec/tessera-fde.md`).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use atrium_fde::{write_boot_file_atomic_with_bak, ArcaFdeClient, BootRwGuard};
use atrium_tpm::crypto::verifying_key_to_point;
use atrium_tpm::fde::{
    derive_fde_subkeys, derive_volume_key, encode_recovery_key, seal_passphrase_or_recovery_slot,
    FdeHeader, FdeHwm, FdeVolumeEntry, FDE_ARGON2_MEM_KIB, FDE_ARGON2_TIME,
    FDE_HDR_ROOT_REQUIRED, FDE_HDR_VERSION, FDE_HWM_VERSION, FDE_NV_HWM_INDEX,
    FDE_ROLE_DATA, FDE_ROLE_ROOT, FDE_ROLE_ROOT_A, FDE_ROLE_ROOT_B, FDE_SLOT_PASSPHRASE,
    FDE_SLOT_RECOVERY, FDE_SLOT_TPM2, FDE_SLOT_TPM_PIN_REQUIRED, FDE_SUITE_XAES_256_GCM,
    FDE_SUITE_XCHACHA20_POLY,
};
use p256::ecdsa::SigningKey;
use zeroize::Zeroizing;

fn read_secret_from_fd(fd: i32) -> io::Result<Zeroizing<Vec<u8>>> {
    if fd < 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid fd"));
    }
    // SAFETY: Caller explicitly passed `--*-fd N` inherited across exec.
    let f = unsafe { File::from_raw_fd(fd) };
    let mut buf = Zeroizing::new(Vec::new());
    f.take(1024).read_to_end(&mut *buf)?;
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(buf)
}

fn read_sysctl(name: &str) -> Option<String> {
    let out = Command::new("/sbin/sysctl").args(["-n", name]).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn decode_hex_fixed<const N: usize>(s: &str) -> Result<[u8; N], String> {
    if s.len() != N * 2 {
        return Err(format!("expected {} hex chars, got {}", N * 2, s.len()));
    }
    let mut out = [0u8; N];
    for (i, pair) in s.as_bytes().chunks_exact(2).enumerate() {
        let hs = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
        out[i] = u8::from_str_radix(hs, 16).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

fn parse_signer_pubkey(boot_dir: &Path, hex_opt: Option<&str>) -> Result<([u8; 32], [u8; 32]), String> {
    if let Some(h) = hex_opt {
        let b = decode_hex_fixed::<65>(h)?;
        if b[0] != 0x04 {
            return Err("signer SEC1 pubkey must start with 0x04".into());
        }
        let mut x = [0u8; 32];
        let mut y = [0u8; 32];
        x.copy_from_slice(&b[1..33]);
        y.copy_from_slice(&b[33..65]);
        return Ok((x, y));
    }
    let pol_path = boot_dir.join("boot.policy");
    let bytes = fs::read(&pol_path).map_err(|e| format!("read {}: {e}", pol_path.display()))?;
    let pol = atrium_tpm::BootPolicy::decode(&bytes).map_err(|e| format!("decode boot.policy: {e}"))?;
    let mut x = [0u8; 32];
    let mut y = [0u8; 32];
    if pol.boot_pubkey.x.len() != 32 || pol.boot_pubkey.y.len() != 32 {
        return Err("boot.policy pubkey coordinate length invalid".into());
    }
    x.copy_from_slice(&pol.boot_pubkey.x);
    y.copy_from_slice(&pol.boot_pubkey.y);
    Ok((x, y))
}

fn slot_summary(s: &atrium_tpm::fde::FdeKeySlot) -> &'static str {
    match s.slot_type {
        FDE_SLOT_PASSPHRASE => "passphrase",
        FDE_SLOT_TPM2 if (s.slot_flags & FDE_SLOT_TPM_PIN_REQUIRED) != 0 => "tpm-pin",
        FDE_SLOT_TPM2 => "tpm-sealed",
        FDE_SLOT_RECOVERY => "recovery",
        _ => "unknown",
    }
}

fn cmd_status(boot_dir: &Path, json_out: bool) -> Result<(), String> {
    let sys_active = read_sysctl("kern.tessera.fde_active").as_deref() == Some("1");
    let sys_mode = read_sysctl("kern.tessera.fde_mode").unwrap_or_else(|| "none".into());
    let arca = ArcaFdeClient::connect_default().and_then(|mut c| c.status()).ok();
    let hdr_path = boot_dir.join("fde.hdr");
    let hdr = fs::read(&hdr_path)
        .ok()
        .and_then(|b| FdeHeader::decode(&b).ok());

    if json_out {
        let slots: Vec<&str> = hdr
            .as_ref()
            .map(|h| h.slots.iter().map(slot_summary).collect())
            .unwrap_or_default();
        let val = serde_json::json!({
            "sysctl_active": sys_active,
            "sysctl_mode": sys_mode,
            "arca": arca,
            "hdr_present": hdr.is_some(),
            "hdr_slots": slots,
            "hdr_nvols": hdr.as_ref().map(|h| h.vols.len()).unwrap_or(0),
        });
        println!("{}", serde_json::to_string_pretty(&val).unwrap());
    } else {
        println!("fde_active: {}", if sys_active { 1 } else { 0 });
        println!("fde_mode:   {sys_mode}");
        if let Some(st) = arca {
            println!("arca_mk:    {}", if st.has_stored_mk { "present" } else { "missing" });
            println!("exported:   {}", st.exported);
        } else {
            println!("arca_mk:    unavailable");
        }
        if let Some(h) = hdr {
            println!(
                "hdr:        {} vol(s), suite={}, slots={:?}",
                h.vols.len(),
                h.enc_suite,
                h.slots.iter().map(slot_summary).collect::<Vec<_>>()
            );
        } else {
            println!("hdr:        absent ({})", hdr_path.display());
        }
    }
    Ok(())
}

/// Offline header/HWM & volume-key generator for Conditor / VM test gates.
fn cmd_init_hdr(args: &[String]) -> Result<(), String> {
    let mut boot_dir = PathBuf::from("/boot");
    let mut pass: Option<Zeroizing<Vec<u8>>> = None;
    let mut mk: Option<Zeroizing<[u8; 32]>> = None;
    let mut key_id = [0u8; 16];
    let mut vol_uuid = [0u8; 16];
    let mut vol_role = FDE_ROLE_ROOT;
    let mut vol_label = String::from("atrium-root");
    let mut suite = FDE_SUITE_XAES_256_GCM;
    let mut mem_kib = FDE_ARGON2_MEM_KIB;
    let mut time = FDE_ARGON2_TIME;
    let mut rec_out: Option<PathBuf> = None;
    let mut vk_out: Option<PathBuf> = None;
    let mut tpm_sign_key: Option<Zeroizing<[u8; 32]>> = None;
    let mut tpm_pin: Option<Zeroizing<Vec<u8>>> = None;
    let mut swtpm_spec: Option<String> = None;
    let mut boot_policy_out: Option<(PathBuf, String)> = None;

    let mut i = 0;
    while i < args.len() {
        let next = |idx: &mut usize| -> Result<&str, String> {
            *idx += 1;
            args.get(*idx)
                .map(String::as_str)
                .ok_or_else(|| format!("missing value for {}", args[*idx - 1]))
        };
        match args[i].as_str() {
            "--boot-dir" => boot_dir = PathBuf::from(next(&mut i)?),
            "--mk-hex" => mk = Some(Zeroizing::new(decode_hex_fixed::<32>(next(&mut i)?)?)),
            "--key-id-hex" => key_id = decode_hex_fixed::<16>(next(&mut i)?)?,
            "--vol-uuid-hex" => vol_uuid = decode_hex_fixed::<16>(next(&mut i)?)?,
            "--vol-role" => {
                vol_role = match next(&mut i)? {
                    "root" => FDE_ROLE_ROOT,
                    "root-a" => FDE_ROLE_ROOT_A,
                    "root-b" => FDE_ROLE_ROOT_B,
                    "data" => FDE_ROLE_DATA,
                    other => return Err(format!("unknown --vol-role {other}")),
                };
            }
            "--vol-label" => vol_label = next(&mut i)?.to_string(),
            "--suite" => {
                suite = match next(&mut i)? {
                    "xaes" => FDE_SUITE_XAES_256_GCM,
                    "xchacha" => FDE_SUITE_XCHACHA20_POLY,
                    other => return Err(format!("unknown --suite {other}")),
                };
            }
            "--passphrase-fd" => {
                let fd: i32 = next(&mut i)?.parse().map_err(|e| format!("bad fd: {e}"))?;
                pass = Some(read_secret_from_fd(fd).map_err(|e| e.to_string())?);
            }
            "--argon2-mem-kib" => mem_kib = next(&mut i)?.parse().map_err(|e| format!("{e}"))?,
            "--argon2-time" => time = next(&mut i)?.parse().map_err(|e| format!("{e}"))?,
            "--recovery-out" => rec_out = Some(PathBuf::from(next(&mut i)?)),
            "--vol-key-out" => vk_out = Some(PathBuf::from(next(&mut i)?)),
            "--tpm-swtpm" => swtpm_spec = Some(next(&mut i)?.to_string()),
            "--tpm-signer-hex" => {
                tpm_sign_key = Some(Zeroizing::new(decode_hex_fixed::<32>(next(&mut i)?)?))
            }
            "--pin-fd" => {
                let fd: i32 = next(&mut i)?.parse().map_err(|e| format!("bad fd: {e}"))?;
                tpm_pin = Some(read_secret_from_fd(fd).map_err(|e| e.to_string())?);
            }
            "--boot-policy-manifest" => {
                let m = next(&mut i)?.to_string();
                boot_policy_out = Some((boot_dir.clone(), m));
            }
            other => return Err(format!("unknown init-hdr arg {other}")),
        }
        i += 1;
    }

    let mk = match mk {
        Some(v) => v,
        None => {
            let mut m = Zeroizing::new([0u8; 32]);
            atrium_tpm::crypto::fill_random(&mut *m).map_err(|e| format!("{e}"))?;
            m
        }
    };
    if key_id == [0u8; 16] {
        atrium_tpm::crypto::fill_random(&mut key_id).map_err(|e| format!("{e}"))?;
    }
    if vol_uuid == [0u8; 16] {
        atrium_tpm::crypto::fill_random(&mut vol_uuid).map_err(|e| format!("{e}"))?;
    }

    let mut rec_raw = Zeroizing::new([0u8; 16]);
    atrium_tpm::crypto::fill_random(&mut *rec_raw).map_err(|e| format!("{e}"))?;
    let rec_str = encode_recovery_key(&rec_raw);
    let rec_slot = seal_passphrase_or_recovery_slot(
        FDE_SLOT_RECOVERY,
        &key_id,
        &*rec_raw,
        &mk,
        mem_kib,
        time,
    )
    .map_err(|e| format!("{e}"))?;

    let mut slots = Vec::new();
    let mut srk_pub_x = [0u8; 32];
    let mut srk_pub_y = [0u8; 32];
    let mut flags = FDE_HDR_ROOT_REQUIRED;
    let mut nv_val = 1u64;

    if let (Some(spec_str), Some(sign_raw)) = (swtpm_spec.as_deref(), tpm_sign_key.as_ref()) {
        let sk = SigningKey::from_slice(&**sign_raw).map_err(|e| format!("signer key: {e}"))?;
        let signer_pt = verifying_key_to_point(sk.verifying_key()).map_err(|e| format!("{e}"))?;
        let spec = if let Some(p) = spec_str.strip_prefix("unix:") {
            atrium_tpm::transport::SwtpmSpec::Unix(PathBuf::from(p))
        } else {
            atrium_tpm::transport::SwtpmSpec::Tcp(spec_str.to_string())
        };
        let tr = atrium_tpm::transport::SwtpmTransport::connect(&spec).map_err(|e| format!("{e}"))?;
        let mut client = atrium_tpm::TpmClient::new(tr);
        let srk = client
            .create_primary(
                atrium_tpm::wire::TPM_RH_OWNER,
                &[],
                &atrium_tpm::wire::TpmtPublic::srk_p256(),
                atrium_tpm::Auth::empty_password(),
            )
            .map_err(|e| format!("{e}"))?;
        let blob = atrium_tpm::fde::seal_fde_mk_to_tpm(
            &mut client,
            srk.handle,
            &srk.out_public,
            &signer_pt,
            atrium_tpm::fde::FDE_POLICY_REF,
            tpm_pin.as_deref().map(|v| v.as_slice()),
            &mk,
        )
        .map_err(|e| format!("{e}"))?;
        srk_pub_x = blob.srk_pub_x;
        srk_pub_y = blob.srk_pub_y;
        flags |= atrium_tpm::fde::FDE_HDR_TPM_PINNED | atrium_tpm::fde::FDE_HDR_HAS_NV_HWM;
        nv_val = atrium_tpm::fde::ensure_fde_nv_counter(&mut client, FDE_NV_HWM_INDEX, 1)
            .map_err(|e| format!("{e}"))?;
        slots.push(
            atrium_tpm::fde::tpm_slot_from_blob(&blob, tpm_pin.is_some(), false)
                .map_err(|e| format!("{e}"))?,
        );
        if let Some((pol_dir, m_path)) = &boot_policy_out {
            let m_bytes = fs::read_to_string(m_path).map_err(|e| format!("{e}"))?;
            let manifest = atrium_tpm::BootManifest::parse(&m_bytes).map_err(|e| format!("{e}"))?;
            let pcrs = atrium_tpm::boot::pcr_selection(false).map_err(|e| format!("{e}"))?;
            let pr = client.pcr_read(&pcrs).map_err(|e| format!("{e}"))?;
            let pcr4: [u8; 32] = pr.digests[0].clone().try_into().map_err(|_| "pcr4")?;
            let mode_str = if tpm_pin.is_some() { "tpm-pin" } else { "tpm-sealed" };
            let (pre, post) = atrium_tpm::fde::sign_fde_boot_policies(
                &sk,
                &manifest,
                &pcr4,
                None,
                mode_str,
                atrium_tpm::fde::FDE_POLICY_REF,
            )
            .map_err(|e| format!("{e}"))?;
            let pre_bytes = pre.encode().map_err(|e| format!("{e}"))?;
            let post_bytes = post.encode().map_err(|e| format!("{e}"))?;
            write_boot_file_atomic_with_bak(pol_dir, "boot.policy", &pre_bytes, 0o644)
                .map_err(|e| e.to_string())?;
            write_boot_file_atomic_with_bak(pol_dir, "boot-post.policy", &post_bytes, 0o644)
                .map_err(|e| e.to_string())?;
        }
        let _ = client.flush_context(srk.handle);
    }

    if let Some(pw) = pass.as_ref() {
        slots.push(
            seal_passphrase_or_recovery_slot(FDE_SLOT_PASSPHRASE, &key_id, pw, &mk, mem_kib, time)
                .map_err(|e| format!("{e}"))?,
        );
    }
    slots.push(rec_slot);

    let vol = FdeVolumeEntry::set_label(vol_role, vol_uuid, key_id, &vol_label)
        .map_err(|e| format!("{e}"))?;
    let mut hdr = FdeHeader {
        version: FDE_HDR_VERSION,
        flags,
        fde_key_id: key_id,
        fde_check: [0; 32],
        tpm_nv_index: FDE_NV_HWM_INDEX,
        enc_suite: suite,
        srk_pub_x,
        srk_pub_y,
        vols: vec![vol],
        slots,
        hdr_mac: [0; 32],
    };
    let hdr_raw = hdr.seal_and_encode(&mk).map_err(|e| format!("{e}"))?;
    let (k_hdr, _, _) = derive_fde_subkeys(&mk, &key_id);
    let mut hwm = FdeHwm {
        version: FDE_HWM_VERSION,
        fde_key_id: key_id,
        nv_counter: nv_val,
        gen_root: 0,
        gen_root_a: 0,
        gen_root_b: 0,
        gen_data: 0,
        hwm_mac: [0; 32],
    };
    let hwm_raw = hwm.seal_and_encode(&k_hdr);

    let _guard = BootRwGuard::acquire_default(&boot_dir).map_err(|e| e.to_string())?;
    write_boot_file_atomic_with_bak(&boot_dir, "fde.hdr", &hdr_raw, 0o600)
        .map_err(|e| e.to_string())?;
    write_boot_file_atomic_with_bak(&boot_dir, "fde.hwm", &hwm_raw, 0o600)
        .map_err(|e| e.to_string())?;

    if let Some(p) = rec_out {
        fs::write(&p, rec_str.as_bytes()).map_err(|e| e.to_string())?;
    } else {
        println!("recovery_key: {}", &*rec_str);
    }
    if let Some(vk_path) = vk_out {
        let vk = derive_volume_key(&mk, vol_role, &vol_uuid).map_err(|e| format!("{e}"))?;
        let mut combined = Zeroizing::new([0u8; 64]);
        combined[..32].copy_from_slice(&*vk);
        combined[32..].copy_from_slice(&*vk); // second half for caller split/format if needed; write raw 32 bytes:
        use std::os::unix::fs::OpenOptionsExt;
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&vk_path)
            .map_err(|e| e.to_string())?;
        f.write_all(&*vk).map_err(|e| e.to_string())?;
        drop(combined);
    }
    Ok(())
}

fn run(argv: &[String]) -> Result<(), String> {
    if argv.len() < 2 {
        return Err("usage: atrium-fde <status|unlock-status|set-pin|clear-pin|change-passphrase|rotate-recovery|reseal-tpm|hwm-bump|init-hdr> ...".into());
    }
    let mut boot_dir = PathBuf::from("/boot");
    let mut i = 2;
    let sub = argv[1].as_str();
    match sub {
        "status" | "unlock-status" => {
            let mut json_out = false;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--boot-dir" => {
                        i += 1;
                        boot_dir = PathBuf::from(argv.get(i).ok_or("missing --boot-dir")?);
                    }
                    "--json" => json_out = true,
                    other => return Err(format!("unknown arg {other}")),
                }
                i += 1;
            }
            if sub == "unlock-status" && !json_out {
                println!(
                    "fde_active={} fde_mode={}",
                    read_sysctl("kern.tessera.fde_active").unwrap_or_else(|| "0".into()),
                    read_sysctl("kern.tessera.fde_mode").unwrap_or_else(|| "none".into())
                );
                return Ok(());
            }
            cmd_status(&boot_dir, json_out)
        }
        "set-pin" | "clear-pin" | "reseal-tpm" => {
            let mut pin_fd: Option<i32> = None;
            let mut pcr7 = false;
            let mut signer_hex: Option<String> = None;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--boot-dir" => {
                        i += 1;
                        boot_dir = PathBuf::from(argv.get(i).ok_or("missing --boot-dir")?);
                    }
                    "--pin-fd" => {
                        i += 1;
                        pin_fd = Some(argv.get(i).ok_or("missing --pin-fd")?.parse().map_err(|e| format!("{e}"))?);
                    }
                    "--pcr7" => pcr7 = true,
                    "--signer-pubkey-hex" => {
                        i += 1;
                        signer_hex = Some(argv.get(i).ok_or("missing --signer-pubkey-hex")?.clone());
                    }
                    other => return Err(format!("unknown arg {other}")),
                }
                i += 1;
            }
            let (sx, sy) = parse_signer_pubkey(&boot_dir, signer_hex.as_deref())?;
            let hdr_raw = fs::read(boot_dir.join("fde.hdr")).map_err(|e| e.to_string())?;
            let mut c = ArcaFdeClient::connect_default().map_err(|e| e.to_string())?;
            let new_hdr = if sub == "set-pin" {
                let fd = pin_fd.ok_or("set-pin requires --pin-fd")?;
                let pin = read_secret_from_fd(fd).map_err(|e| e.to_string())?;
                c.set_pin(&hdr_raw, &pin, &sx, &sy, pcr7)
                    .map_err(|e| e.to_string())?
            } else {
                c.clear_pin(&hdr_raw, &sx, &sy, pcr7)
                    .map_err(|e| e.to_string())?
            };
            let _guard = BootRwGuard::acquire_default(&boot_dir).map_err(|e| e.to_string())?;
            write_boot_file_atomic_with_bak(&boot_dir, "fde.hdr", &new_hdr, 0o600)
                .map_err(|e| e.to_string())
        }
        "change-passphrase" => {
            let mut pass_fd: Option<i32> = None;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--boot-dir" => {
                        i += 1;
                        boot_dir = PathBuf::from(argv.get(i).ok_or("missing --boot-dir")?);
                    }
                    "--passphrase-fd" => {
                        i += 1;
                        pass_fd = Some(argv.get(i).ok_or("missing --passphrase-fd")?.parse().map_err(|e| format!("{e}"))?);
                    }
                    other => return Err(format!("unknown arg {other}")),
                }
                i += 1;
            }
            let fd = pass_fd.ok_or("change-passphrase requires --passphrase-fd")?;
            let pw = read_secret_from_fd(fd).map_err(|e| e.to_string())?;
            let hdr_raw = fs::read(boot_dir.join("fde.hdr")).map_err(|e| e.to_string())?;
            let mut c = ArcaFdeClient::connect_default().map_err(|e| e.to_string())?;
            let new_hdr = c
                .change_passphrase(&hdr_raw, &pw, FDE_ARGON2_MEM_KIB, FDE_ARGON2_TIME)
                .map_err(|e| e.to_string())?;
            let _guard = BootRwGuard::acquire_default(&boot_dir).map_err(|e| e.to_string())?;
            write_boot_file_atomic_with_bak(&boot_dir, "fde.hdr", &new_hdr, 0o600)
                .map_err(|e| e.to_string())
        }
        "rotate-recovery" => {
            while i < argv.len() {
                match argv[i].as_str() {
                    "--boot-dir" => {
                        i += 1;
                        boot_dir = PathBuf::from(argv.get(i).ok_or("missing --boot-dir")?);
                    }
                    other => return Err(format!("unknown arg {other}")),
                }
                i += 1;
            }
            let hdr_raw = fs::read(boot_dir.join("fde.hdr")).map_err(|e| e.to_string())?;
            let mut c = ArcaFdeClient::connect_default().map_err(|e| e.to_string())?;
            let (new_hdr, code) = c
                .rotate_recovery(&hdr_raw, FDE_ARGON2_MEM_KIB, FDE_ARGON2_TIME)
                .map_err(|e| e.to_string())?;
            let _guard = BootRwGuard::acquire_default(&boot_dir).map_err(|e| e.to_string())?;
            write_boot_file_atomic_with_bak(&boot_dir, "fde.hdr", &new_hdr, 0o600)
                .map_err(|e| e.to_string())?;
            println!("{}", &*code);
            Ok(())
        }
        "hwm-bump" => {
            let mut bump_nv = false;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--boot-dir" => {
                        i += 1;
                        boot_dir = PathBuf::from(argv.get(i).ok_or("missing --boot-dir")?);
                    }
                    "--bump-nv" => bump_nv = true,
                    other => return Err(format!("unknown arg {other}")),
                }
                i += 1;
            }
            let hdr_raw = fs::read(boot_dir.join("fde.hdr")).map_err(|e| e.to_string())?;
            let hwm_raw = fs::read(boot_dir.join("fde.hwm")).map_err(|e| e.to_string())?;
            if hwm_raw.len() != atrium_tpm::fde::FDE_HWM_SIZE {
                return Err("fde.hwm length mismatch".into());
            }
            let nv = u64::from_le_bytes(hwm_raw[32..40].try_into().unwrap());
            let gr = u64::from_le_bytes(hwm_raw[40..48].try_into().unwrap());
            let ga = u64::from_le_bytes(hwm_raw[48..56].try_into().unwrap());
            let gb = u64::from_le_bytes(hwm_raw[56..64].try_into().unwrap());
            let gd = u64::from_le_bytes(hwm_raw[64..72].try_into().unwrap());
            let mut c = ArcaFdeClient::connect_default().map_err(|e| e.to_string())?;
            let (new_hdr, new_hwm) = c
                .update_hdr_mac(&hdr_raw, nv, gr, ga, gb, gd, bump_nv)
                .map_err(|e| e.to_string())?;
            let _guard = BootRwGuard::acquire_default(&boot_dir).map_err(|e| e.to_string())?;
            write_boot_file_atomic_with_bak(&boot_dir, "fde.hdr", &new_hdr, 0o600)
                .map_err(|e| e.to_string())?;
            write_boot_file_atomic_with_bak(&boot_dir, "fde.hwm", &new_hwm, 0o600)
                .map_err(|e| e.to_string())
        }
        "init-hdr" => cmd_init_hdr(&argv[2..]),
        other => Err(format!("unknown subcommand {other}")),
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    if let Err(e) = run(&argv) {
        eprintln!("atrium-fde: {e}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
