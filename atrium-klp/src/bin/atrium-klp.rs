//! Host KLP patch builder, signer, and verifier (`atrium-klp`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use atrium_klp::abi::{
    read_cstr, KlpArch, KlpFuncDesc, KlpRelocDesc, KLP_FUNCS_SEC, KLP_MAX_ELF_SIZE,
    KLP_MAX_SIG_SIZE, KLP_RELOC_SEC,
};
use atrium_klp::diff::diff_objects_for_arch;
use atrium_klp::emit::{emit_klp_module_for_arch, validate_patch_name};
use atrium_klp::sig::{
    load_verifying_key_pem, read_elf_build_id, read_file_bounded, verify_envelope, EnvelopeKind,
    KLP_MAX_KEY_FILE_BYTES,
};
#[cfg(not(feature = "token-signing"))]
use atrium_klp::sig::{load_signing_key_pem, sign_payload, validate_key_text_bounds};
#[cfg(feature = "token-signing")]
use atrium_klp::sig::sign_payload_with_key_text;
use object::{Object, ObjectSection};

const KLP_MAX_TARGET_ELF_BYTES: usize = 512 * 1024 * 1024;

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         atrium-klp build --base-dir <dir|file> --patched-dir <dir|file> --target-elf <elf> --target-name <name> --output <out.klp.ko> [--name <patch-name>] [--arch <aarch64|x86_64>]\n  \
         atrium-klp sign --patch <in.klp.ko> --target-elf <elf> --target-name <name> --key <priv.pem|keyref> --output <out.sig> [--epoch <N>] [--kind <klp|kmod>] [--key-id <hex>] [--pub <pub.pem>]\n  \
         atrium-klp verify --patch <in.klp.ko> --sig <in.sig> --pubkey <pub.pem> [--target-elf <elf>] [--target-name <name>] [--min-epoch <N>]\n  \
         atrium-klp inspect <patch.klp.ko>"
    );
}

fn read_utf8_bounded(path: &Path, max_bytes: usize, label: &str) -> Result<String, String> {
    let bytes = read_file_bounded(path, max_bytes).map_err(|e| format!("read {label}: {e}"))?;
    String::from_utf8(bytes).map_err(|_| format!("{label} '{}' is not valid UTF-8", path.display()))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_usage();
        return if args.is_empty() {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        };
    }

    let res = match args[0].as_str() {
        "build" => cmd_build(&args[1..]),
        "sign" => cmd_sign(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "inspect" => cmd_inspect(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("atrium-klp: error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn take_opt<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    if *i >= args.len() {
        return Err(format!("missing value for {flag}"));
    }
    Ok(args[*i].as_str())
}

fn cmd_build(args: &[String]) -> Result<(), String> {
    let mut base_dir: Option<PathBuf> = None;
    let mut patched_dir: Option<PathBuf> = None;
    let mut target_elf: Option<PathBuf> = None;
    let mut target_name: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut patch_name: Option<String> = None;
    let mut arch_override: Option<KlpArch> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--base-dir" => base_dir = Some(PathBuf::from(take_opt(args, &mut i, "--base-dir")?)),
            "--patched-dir" => {
                patched_dir = Some(PathBuf::from(take_opt(args, &mut i, "--patched-dir")?))
            }
            "--target-elf" => {
                target_elf = Some(PathBuf::from(take_opt(args, &mut i, "--target-elf")?))
            }
            "--target-name" => {
                target_name = Some(take_opt(args, &mut i, "--target-name")?.to_owned())
            }
            "--output" | "-o" => {
                output = Some(PathBuf::from(take_opt(args, &mut i, "--output")?))
            }
            "--name" => patch_name = Some(take_opt(args, &mut i, "--name")?.to_owned()),
            "--arch" => {
                let v = take_opt(args, &mut i, "--arch")?;
                arch_override = Some(KlpArch::parse(v)?);
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let base_dir = base_dir.ok_or("--base-dir is required")?;
    let patched_dir = patched_dir.ok_or("--patched-dir is required")?;
    let target_elf = target_elf.ok_or("--target-elf is required")?;
    let target_name = target_name.ok_or("--target-name is required")?;
    let output = output.ok_or("--output is required")?;
    let patch_name = patch_name.unwrap_or_else(|| target_name.clone());
    validate_patch_name(&patch_name).map_err(|e| e.to_string())?;

    let target_bytes = fs::read(&target_elf).map_err(|e| format!("read target-elf: {e}"))?;
    let detected_arch = KlpArch::detect_from_elf_bytes(&target_bytes)?;
    if let Some(explicit) = arch_override {
        if explicit != detected_arch {
            return Err(format!(
                "--arch {} does not match --target-elf architecture {}",
                explicit.as_str(),
                detected_arch.as_str()
            ));
        }
    }
    let target_arch = arch_override.unwrap_or(detected_arch);

    let diff = diff_objects_for_arch(&base_dir, &patched_dir, Some(target_arch))
        .map_err(|e| e.to_string())?;
    let func_count = diff.changed_functions.len();
    let extra_count = diff.extra_functions.len();
    let ro_count = diff.bundled_rodata.len();

    emit_klp_module_for_arch(
        &diff,
        &target_elf,
        &target_name,
        &patch_name,
        &output,
        Some(target_arch),
    )
    .map_err(|e| e.to_string())?;

    println!(
        "built {} (arch={}, name='{}', target='{}', changed_funcs={}, helpers={}, rodata_secs={})",
        output.display(),
        target_arch.as_str(),
        patch_name,
        target_name,
        func_count,
        extra_count,
        ro_count
    );
    Ok(())
}

fn cmd_sign(args: &[String]) -> Result<(), String> {
    let mut patch: Option<PathBuf> = None;
    let mut target_elf: Option<PathBuf> = None;
    let mut target_name: Option<String> = None;
    let mut key_path: Option<PathBuf> = None;
    let mut pub_path: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut epoch: u64 = 1;
    let mut kind = EnvelopeKind::Klp;
    let mut key_id_override: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--patch" => patch = Some(PathBuf::from(take_opt(args, &mut i, "--patch")?)),
            "--target-elf" => {
                target_elf = Some(PathBuf::from(take_opt(args, &mut i, "--target-elf")?))
            }
            "--target-name" => {
                target_name = Some(take_opt(args, &mut i, "--target-name")?.to_owned())
            }
            "--key" => key_path = Some(PathBuf::from(take_opt(args, &mut i, "--key")?)),
            "--pub" | "--pubkey" => {
                let flag = args[i].as_str();
                pub_path = Some(PathBuf::from(take_opt(args, &mut i, flag)?));
            }
            "--output" | "-o" => {
                output = Some(PathBuf::from(take_opt(args, &mut i, "--output")?))
            }
            "--epoch" => {
                let v = take_opt(args, &mut i, "--epoch")?;
                epoch = v
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --epoch '{v}': {e}"))?;
            }
            "--kind" => {
                let v = take_opt(args, &mut i, "--kind")?;
                kind = match v {
                    "klp" | "KLP" => EnvelopeKind::Klp,
                    "kmod" | "KMOD" => EnvelopeKind::Kmod,
                    _ => return Err(format!("invalid --kind '{v}' (expected klp or kmod)")),
                };
            }
            "--key-id" => key_id_override = Some(take_opt(args, &mut i, "--key-id")?.to_owned()),
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let patch = patch.ok_or("--patch is required")?;
    let target_elf = target_elf.ok_or("--target-elf is required")?;
    let target_name = target_name.ok_or("--target-name is required")?;
    let key_path = key_path.ok_or("--key is required")?;
    let output = output.ok_or("--output is required")?;

    let payload = read_file_bounded(&patch, KLP_MAX_ELF_SIZE).map_err(|e| e.to_string())?;
    let target_bytes =
        read_file_bounded(&target_elf, KLP_MAX_TARGET_ELF_BYTES).map_err(|e| format!("read target-elf: {e}"))?;
    let build_id = read_elf_build_id(&target_bytes).map_err(|e| e.to_string())?;
    let key_text = read_utf8_bounded(&key_path, KLP_MAX_KEY_FILE_BYTES, "key")?;
    let expected_pub_pem = match pub_path {
        Some(ref p) => Some(read_utf8_bounded(p, KLP_MAX_KEY_FILE_BYTES, "pubkey")?),
        None => None,
    };

    #[cfg(feature = "token-signing")]
    let envelope = sign_payload_with_key_text(
        &payload,
        &target_name,
        &build_id,
        kind,
        epoch,
        &key_text,
        expected_pub_pem.as_deref(),
        key_id_override.as_deref(),
    )
    .map_err(|e| e.to_string())?;

    #[cfg(not(feature = "token-signing"))]
    let envelope = {
        validate_key_text_bounds(&key_text).map_err(|e| e.to_string())?;
        let signing_key = load_signing_key_pem(&key_text).map_err(|e| e.to_string())?;
        if let Some(ref pub_pem) = expected_pub_pem {
            let expected_vk = load_verifying_key_pem(pub_pem).map_err(|e| e.to_string())?;
            if p256::ecdsa::VerifyingKey::from(&signing_key) != expected_vk {
                return Err("--pub public key does not match --key signer".into());
            }
        }
        sign_payload(
            &payload,
            &target_name,
            &build_id,
            kind,
            epoch,
            &signing_key,
            key_id_override.as_deref(),
        )
        .map_err(|e| e.to_string())?
    };

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    fs::write(&output, envelope).map_err(|e| format!("write {}: {e}", output.display()))?;

    println!(
        "signed {} -> {} (target='{}', build_id={}, epoch={}, bytes={})",
        patch.display(),
        output.display(),
        target_name,
        hex::encode(&build_id),
        epoch,
        envelope.len()
    );
    Ok(())
}

fn cmd_verify(args: &[String]) -> Result<(), String> {
    let mut patch: Option<PathBuf> = None;
    let mut sig: Option<PathBuf> = None;
    let mut pubkey: Option<PathBuf> = None;
    let mut target_elf: Option<PathBuf> = None;
    let mut target_name: Option<String> = None;
    let mut min_epoch: u64 = 0;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--patch" => patch = Some(PathBuf::from(take_opt(args, &mut i, "--patch")?)),
            "--sig" => sig = Some(PathBuf::from(take_opt(args, &mut i, "--sig")?)),
            "--pubkey" => pubkey = Some(PathBuf::from(take_opt(args, &mut i, "--pubkey")?)),
            "--target-elf" => {
                target_elf = Some(PathBuf::from(take_opt(args, &mut i, "--target-elf")?))
            }
            "--target-name" => {
                target_name = Some(take_opt(args, &mut i, "--target-name")?.to_owned())
            }
            "--min-epoch" => {
                let v = take_opt(args, &mut i, "--min-epoch")?;
                min_epoch = v
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --min-epoch '{v}': {e}"))?;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let patch = patch.ok_or("--patch is required")?;
    let sig = sig.ok_or("--sig is required")?;
    let pubkey = pubkey.ok_or("--pubkey is required")?;

    let payload = read_file_bounded(&patch, KLP_MAX_ELF_SIZE).map_err(|e| e.to_string())?;
    let sig_bytes = read_file_bounded(&sig, KLP_MAX_SIG_SIZE).map_err(|e| e.to_string())?;
    let pub_pem = read_utf8_bounded(&pubkey, KLP_MAX_KEY_FILE_BYTES, "pubkey")?;
    let vk = load_verifying_key_pem(&pub_pem).map_err(|e| e.to_string())?;

    let expected_bid = if let Some(elf_path) = target_elf {
        let elf_bytes = read_file_bounded(&elf_path, KLP_MAX_TARGET_ELF_BYTES)
            .map_err(|e| format!("read target-elf: {e}"))?;
        Some(read_elf_build_id(&elf_bytes).map_err(|e| e.to_string())?)
    } else {
        None
    };

    let env = verify_envelope(
        &sig_bytes,
        &payload,
        target_name.as_deref(),
        expected_bid.as_deref(),
        min_epoch,
        &vk,
    )
    .map_err(|e| e.to_string())?;

    println!(
        "verified {} (target='{}', kind={:?}, epoch={}, build_id={}, key_id={})",
        patch.display(),
        env.target_name,
        env.kind,
        env.patch_epoch,
        hex::encode(&env.target_build_id),
        env.key_id
    );
    Ok(())
}

fn cmd_inspect(args: &[String]) -> Result<(), String> {
    if args.len() != 1 {
        return Err("usage: atrium-klp inspect <patch.klp.ko>".into());
    }
    let bytes = read_file_bounded(Path::new(&args[0]), KLP_MAX_ELF_SIZE).map_err(|e| e.to_string())?;
    let obj = object::File::parse(bytes.as_slice()).map_err(|e| e.to_string())?;

    if let Some(name_sec) = obj.section_by_name(".klp.name") {
        let data = name_sec.data().map_err(|e| e.to_string())?;
        println!("patch_name: {}", read_cstr(data));
    }

    if let Some(funcs_sec) = obj.section_by_name(KLP_FUNCS_SEC) {
        let data = funcs_sec.data().map_err(|e| e.to_string())?;
        if data.len() % 240 != 0 {
            return Err(format!(".klp.funcs size {} not a multiple of 240", data.len()));
        }
        println!("funcs ({}):", data.len() / 240);
        for chunk in data.chunks_exact(240) {
            let d = KlpFuncDesc::from_le_bytes(chunk).unwrap();
            println!(
                "  magic=0x{:08x} v{} obj='{}' fn='{}' sympos={} new_addr=0x{:x} old_sz={} new_sz={}",
                d.magic,
                d.version,
                read_cstr(&d.target_obj),
                read_cstr(&d.old_name),
                d.old_sympos,
                d.new_addr,
                d.old_size,
                d.new_size
            );
        }
    }

    if let Some(reloc_sec) = obj.section_by_name(KLP_RELOC_SEC) {
        let data = reloc_sec.data().map_err(|e| e.to_string())?;
        if data.len() % 224 != 0 {
            return Err(format!(".klp.reloc size {} not a multiple of 224", data.len()));
        }
        println!("relocs ({}):", data.len() / 224);
        for chunk in data.chunks_exact(224) {
            let d = KlpRelocDesc::from_le_bytes(chunk).unwrap();
            println!(
                "  obj='{}' sym='{}' sympos={} patch_off=0x{:x} addend={} type={}",
                read_cstr(&d.target_obj),
                read_cstr(&d.sym_name),
                d.sympos,
                d.patch_offset,
                d.addend,
                d.reloc_type
            );
        }
    }
    Ok(())
}
