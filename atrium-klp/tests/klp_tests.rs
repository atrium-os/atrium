use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use atrium_klp::abi::{
    read_cstr, KlpFuncDesc, KlpRelocDesc, KLP_FUNCS_SEC, KLP_FUNC_DESC_MAGIC,
    KLP_FUNC_DESC_VERSION, KLP_RELOC_SEC, KLP_SIG_ENVELOPE_SIZE,
};
use atrium_klp::denylist::DenylistError;
use atrium_klp::diff::{diff_objects, DiffError};
use atrium_klp::dwarf::DwarfGuardError;
use atrium_klp::emit::{emit_klp_module, find_ld_lld};
use atrium_klp::sig::{
    domain_separated_message, load_signing_key_pem, load_verifying_key_pem, read_elf_build_id,
    sign_payload, verify_envelope, EnvelopeKind, SigEnvelope, SigError,
};
use object::read::elf::{ElfFile64, FileHeader};
use object::{LittleEndian, Object, ObjectSection};
use p256::ecdsa::{SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use p256::SecretKey;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn find_clang() -> PathBuf {
    if let Ok(p) = std::env::var("CLANG_PATH") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return pb;
        }
    }
    for cand in [
        "/opt/homebrew/opt/llvm/bin/clang",
        "/usr/local/opt/llvm/bin/clang",
        "/usr/bin/clang",
    ] {
        let pb = PathBuf::from(cand);
        if pb.is_file() {
            return pb;
        }
    }
    PathBuf::from("clang")
}

fn compile_c_arm64_ex(src: &Path, obj: &Path, patchable: bool, dwarf: bool, pic: bool) {
    let clang = find_clang();
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=aarch64-unknown-freebsd16")
        .arg("-O2")
        .arg("-ffunction-sections")
        .arg("-fdata-sections")
        .arg("-mbranch-protection=standard");
    if pic {
        cmd.arg("-fPIC");
    }
    if dwarf {
        cmd.arg("-gdwarf-4");
    }
    if patchable {
        cmd.arg("-fpatchable-function-entry=2,0");
    }
    let out = cmd
        .arg("-c")
        .arg(src)
        .arg("-o")
        .arg(obj)
        .output()
        .expect("run clang");
    assert!(
        out.status.success(),
        "clang failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn compile_c_arm64(src: &Path, obj: &Path, patchable: bool, dwarf: bool) {
    compile_c_arm64_ex(src, obj, patchable, dwarf, false);
}

fn link_target_elf(obj: &Path, target_elf: &Path, shared: bool) {
    let ld_lld = find_ld_lld().expect("find ld.lld");
    let mut cmd = Command::new(&ld_lld);
    cmd.arg("-m").arg("aarch64elf").arg("--build-id=sha1");
    if shared {
        cmd.arg("-Bshareable").arg("-znotext").arg("-znorelro");
    } else {
        cmd.arg("-e").arg("target_fn");
    }
    let out = cmd
        .arg(obj)
        .arg("-o")
        .arg(target_elf)
        .output()
        .expect("run ld.lld");
    assert!(
        out.status.success(),
        "ld.lld target link failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn end_to_end_c_fixture_build_and_sign_verify() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("base.c");
    let patched_c = dir.path().join("patched.c");
    let base_o = dir.path().join("base.o");
    let patched_o = dir.path().join("patched.o");
    let target_ko = dir.path().join("tessera_fs.ko");
    let out_klp = dir.path().join("fix1.klp.ko");

    let base_src = r#"
struct widget {
    int id;
    long flags;
};

struct list_node {
    int val;
    struct list_node *next;
};

enum widget_mode {
    WIDGET_FAST = 1,
    WIDGET_SAFE = 2,
};

int g_counter = 7;

__attribute__((noinline))
static int unchanged_static_helper(int x) {
    return x * 3 + 1;
}

__attribute__((noinline))
int unchanged_fn(struct widget *w) {
    const char *tag = "unchanged-banner";
    return w->id + (int)tag[0];
}

__attribute__((noinline))
int target_fn(struct widget *w, enum widget_mode mode, struct list_node *node) {
    int base = unchanged_static_helper(w->id);
    if (mode == WIDGET_SAFE && node != 0) {
        return base + node->val + g_counter;
    }
    return base + (int)w->flags;
}

__attribute__((noinline))
int klp_internal_guard(int x) {
    return x + 100;
}
"#;

    // Patched changes only `target_fn`: adds a new string literal (shifting .rodata),
    // calls `unchanged_static_helper`, reads `g_counter`, and tweaks return value.
    // `unchanged_fn` still reads `"unchanged-banner"` whose .rodata offset shifted!
    let patched_src = r#"
struct widget {
    int id;
    long flags;
};

struct list_node {
    int val;
    struct list_node *next;
};

enum widget_mode {
    WIDGET_FAST = 1,
    WIDGET_SAFE = 2,
};

int g_counter = 7;

__attribute__((noinline))
static int unchanged_static_helper(int x) {
    return x * 3 + 1;
}

__attribute__((noinline))
int unchanged_fn(struct widget *w) {
    const char *tag = "unchanged-banner";
    return w->id + (int)tag[0];
}

__attribute__((noinline))
int target_fn(struct widget *w, enum widget_mode mode, struct list_node *node) {
    const char *msg = "patched-v2";
    int base = unchanged_static_helper(w->id);
    if (mode == WIDGET_SAFE && node != 0) {
        return base + node->val + g_counter + (int)msg[0];
    }
    return base + (int)w->flags + 42;
}

__attribute__((noinline))
int klp_internal_guard(int x) {
    return x + 100;
}
"#;

    fs::write(&base_c, base_src).unwrap();
    fs::write(&patched_c, patched_src).unwrap();
    compile_c_arm64(&base_c, &base_o, true, true);
    compile_c_arm64(&patched_c, &patched_o, true, true);
    link_target_elf(&base_o, &target_ko, false);

    let diff = diff_objects(&base_o, &patched_o).expect("diff_objects should succeed");
    assert_eq!(
        diff.changed_functions.len(),
        1,
        "only target_fn should be detected as changed, got: {:?}",
        diff.changed_functions
            .iter()
            .map(|c| &c.patched.name)
            .collect::<Vec<_>>()
    );
    assert_eq!(diff.changed_functions[0].patched.name, "target_fn");

    emit_klp_module(&diff, &target_ko, "tessera_fs.ko", "fix-widget-1", &out_klp)
        .expect("emit_klp_module");

    let klp_bytes = fs::read(&out_klp).unwrap();
    let elf = ElfFile64::<LittleEndian>::parse(klp_bytes.as_slice()).unwrap();
    assert_eq!(elf.elf_header().e_type(LittleEndian), object::elf::ET_DYN);
    assert_eq!(
        elf.elf_header().e_machine(LittleEndian),
        object::elf::EM_AARCH64
    );

    let name_sec = elf.section_by_name(".klp.name").expect(".klp.name");
    assert_eq!(read_cstr(name_sec.data().unwrap()), "fix-widget-1");

    let funcs_sec = elf.section_by_name(KLP_FUNCS_SEC).expect(".klp.funcs");
    let funcs_data = funcs_sec.data().unwrap();
    assert_eq!(funcs_data.len(), 240);
    let fd = KlpFuncDesc::from_le_bytes(funcs_data).unwrap();
    assert_eq!(fd.magic, KLP_FUNC_DESC_MAGIC);
    assert_eq!(fd.version, KLP_FUNC_DESC_VERSION);
    assert_eq!(read_cstr(&fd.target_obj), "tessera_fs.ko");
    assert_eq!(read_cstr(&fd.old_name), "target_fn");
    assert_eq!(fd.old_sympos, 0);
    assert!(fd.new_addr > 0);
    assert!(fd.old_size > 0);
    assert!(fd.new_size > 0);
    assert_eq!(fd.flags, 0);
    assert_eq!(fd.reserved, 0);

    let reloc_sec = elf.section_by_name(KLP_RELOC_SEC).expect(".klp.reloc");
    let reloc_data = reloc_sec.data().unwrap();
    assert_eq!(reloc_data.len() % 224, 0);
    let relocs: Vec<KlpRelocDesc> = reloc_data
        .chunks_exact(224)
        .map(|c| KlpRelocDesc::from_le_bytes(c).unwrap())
        .collect();
    let sym_names: Vec<String> = relocs.iter().map(|r| read_cstr(&r.sym_name)).collect();
    assert!(
        sym_names.iter().any(|s| s == "unchanged_static_helper"),
        "expected static helper in .klp.reloc, got {sym_names:?}"
    );
    assert!(
        sym_names.iter().any(|s| s == "g_counter"),
        "expected g_counter in .klp.reloc, got {sym_names:?}"
    );
    for r in &relocs {
        if read_cstr(&r.sym_name) == "unchanged_static_helper" {
            assert!(r.sympos >= 1, "static symbol must have 1-based sympos");
        }
        assert!(r.patch_offset >= fd.new_addr && r.patch_offset < fd.new_addr + fd.new_size);
    }

    // Read NT_GNU_BUILD_ID from target_ko, sign, and verify
    let target_bytes = fs::read(&target_ko).unwrap();
    let build_id = read_elf_build_id(&target_bytes).expect("build-id present");
    assert_eq!(build_id.len(), 20);

    let sk = SigningKey::from_bytes(&[0x42u8; 32].into()).unwrap();
    let vk = VerifyingKey::from(&sk);
    let sig_env = sign_payload(
        &klp_bytes,
        "tessera_fs.ko",
        &build_id,
        EnvelopeKind::Klp,
        1,
        &sk,
        None,
    )
    .expect("sign_payload");

    let verified = verify_envelope(
        &sig_env,
        &klp_bytes,
        Some("tessera_fs.ko"),
        Some(&build_id),
        0,
        &vk,
    )
    .expect("verify_envelope");
    assert_eq!(verified.patch_epoch, 1);
    assert_eq!(verified.target_name, "tessera_fs.ko");
    assert_eq!(verified.target_build_id, build_id);
}

#[test]
fn dwarf_guard_rejects_struct_layout_change() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("base.c");
    let patched_c = dir.path().join("patched.c");
    let base_o = dir.path().join("base.o");
    let patched_o = dir.path().join("patched.o");

    fs::write(
        &base_c,
        r#"
struct widget {
    int id;
    long flags;
};
int target_fn(struct widget *w) {
    return w->id + (int)w->flags;
}
"#,
    )
    .unwrap();

    fs::write(
        &patched_c,
        r#"
struct widget {
    int id;
    int injected_pad;
    long flags;
};
int target_fn(struct widget *w) {
    return w->id + w->injected_pad + (int)w->flags;
}
"#,
    )
    .unwrap();

    compile_c_arm64(&base_c, &base_o, true, true);
    compile_c_arm64(&patched_c, &patched_o, true, true);

    let err = diff_objects(&base_o, &patched_o).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, DiffError::DwarfGuard(DwarfGuardError::AbiLayoutChanged { .. }))
            && msg.contains("ABI/struct layout changed for struct widget"),
        "expected ABI/struct layout refusal, got: {msg}"
    );
}

#[test]
fn dwarf_guard_rejects_enum_change_and_missing_dwarf() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("base.c");
    let patched_c = dir.path().join("patched.c");
    let base_o = dir.path().join("base.o");
    let patched_o = dir.path().join("patched.o");

    fs::write(
        &base_c,
        r#"
enum mode { MODE_A = 1, MODE_B = 2 };
int target_fn(enum mode m) { return (int)m; }
"#,
    )
    .unwrap();
    fs::write(
        &patched_c,
        r#"
enum mode { MODE_A = 1, MODE_B = 99 };
int target_fn(enum mode m) { return (int)m + 1; }
"#,
    )
    .unwrap();

    compile_c_arm64(&base_c, &base_o, true, true);
    compile_c_arm64(&patched_c, &patched_o, true, true);
    let err = diff_objects(&base_o, &patched_o).unwrap_err();
    assert!(
        err.to_string().contains("ABI/struct layout changed for enum mode"),
        "unexpected error: {err}"
    );

    // Without -gdwarf-4, must fail closed
    let no_dwarf_o = dir.path().join("no_dwarf.o");
    compile_c_arm64(&patched_c, &no_dwarf_o, true, false);
    let err2 = diff_objects(&base_o, &no_dwarf_o).unwrap_err();
    assert!(
        matches!(
            err2,
            DiffError::DwarfGuard(DwarfGuardError::MissingFunctionDebugInfo(_))
        ),
        "expected MissingFunctionDebugInfo, got: {err2}"
    );
}

#[test]
fn denylist_and_prologue_reject_unpatchable_functions() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("base.c");
    let patched_c = dir.path().join("patched.c");
    let base_o = dir.path().join("base.o");
    let patched_o = dir.path().join("patched.o");

    // 1. Prefix denylist (`klp_*`)
    fs::write(&base_c, "int klp_helper(int x) { return x + 1; }\n").unwrap();
    fs::write(&patched_c, "int klp_helper(int x) { return x + 2; }\n").unwrap();
    compile_c_arm64(&base_c, &base_o, true, true);
    compile_c_arm64(&patched_c, &patched_o, true, true);
    let err = diff_objects(&base_o, &patched_o).unwrap_err();
    assert!(
        matches!(err, DiffError::Denylist(DenylistError::PrefixMatch(_, "klp_"))),
        "expected PrefixMatch, got: {err}"
    );

    // 2. `.klp.nopatch` section
    fs::write(
        &base_c,
        r#"__attribute__((section(".klp.nopatch"))) int critical_fn(int x) { return x + 1; }"#,
    )
    .unwrap();
    fs::write(
        &patched_c,
        r#"__attribute__((section(".klp.nopatch"))) int critical_fn(int x) { return x + 2; }"#,
    )
    .unwrap();
    compile_c_arm64(&base_c, &base_o, true, true);
    compile_c_arm64(&patched_c, &patched_o, true, true);
    let err2 = diff_objects(&base_o, &patched_o).unwrap_err();
    assert!(
        matches!(err2, DiffError::Denylist(DenylistError::NoPatchSection(_))),
        "expected NoPatchSection, got: {err2}"
    );

    // 3. Missing -fpatchable-function-entry=2,0
    fs::write(&base_c, "int normal_fn(int x) { return x + 1; }\n").unwrap();
    fs::write(&patched_c, "int normal_fn(int x) { return x + 2; }\n").unwrap();
    compile_c_arm64(&base_c, &base_o, false, true);
    compile_c_arm64(&patched_c, &patched_o, false, true);
    let err3 = diff_objects(&base_o, &patched_o).unwrap_err();
    assert!(
        matches!(err3, DiffError::Denylist(DenylistError::BadPrologue(_, _))),
        "expected BadPrologue, got: {err3}"
    );
}

#[test]
fn sig_envelope_canonical_and_tamper_tests() {
    let secret = SecretKey::from_bytes(&[0x33u8; 32].into()).unwrap();
    let sk = SigningKey::from(&secret);
    let vk = VerifyingKey::from(&sk);

    // Test PKCS#8 and SEC1 PEM loaders
    let pkcs8_pem = secret.to_pkcs8_pem(LineEnding::LF).unwrap();
    let sec1_pem = secret.to_sec1_pem(LineEnding::LF).unwrap();
    let spki_pem = vk.to_public_key_pem(LineEnding::LF).unwrap();
    let sk1 = load_signing_key_pem(&pkcs8_pem).unwrap();
    let sk2 = load_signing_key_pem(&sec1_pem).unwrap();
    let vk1 = load_verifying_key_pem(&spki_pem).unwrap();
    assert_eq!(VerifyingKey::from(&sk1), vk1);
    assert_eq!(VerifyingKey::from(&sk2), vk1);

    let payload = b"\x7fELFdummy-klp-payload".to_vec();
    let build_id = [0xabu8; 20];
    let env_bytes = sign_payload(
        &payload,
        "kernel",
        &build_id,
        EnvelopeKind::Klp,
        5,
        &sk1,
        None,
    )
    .unwrap();
    assert_eq!(env_bytes.len(), KLP_SIG_ENVELOPE_SIZE);

    // Verify domain-separated message digest formula explicitly
    let parsed = SigEnvelope::from_bytes(&env_bytes).unwrap();
    let prefix = parsed.encode_signed_prefix().unwrap();
    assert_eq!(&prefix[..], &env_bytes[0..238]);
    let msg = domain_separated_message(&prefix);
    assert_eq!(&msg[0..17], b"atrium-klp-sig/1\0");
    let _prehash: [u8; 32] = Sha256::digest(&msg).into();

    // Positive verification
    assert!(verify_envelope(&env_bytes, &payload, Some("kernel"), Some(&build_id), 4, &vk1).is_ok());

    // Wrong key
    let wrong_sk = SigningKey::from_bytes(&[0x77u8; 32].into()).unwrap();
    let wrong_vk = VerifyingKey::from(&wrong_sk);
    assert!(matches!(
        verify_envelope(&env_bytes, &payload, Some("kernel"), Some(&build_id), 4, &wrong_vk),
        Err(SigError::VerifyFailed(_))
    ));

    // Tampered payload
    let mut bad_payload = payload.clone();
    bad_payload[5] ^= 0xff;
    assert!(matches!(
        verify_envelope(&env_bytes, &bad_payload, Some("kernel"), Some(&build_id), 4, &vk1),
        Err(SigError::VerifyFailed(_))
    ));

    // Anti-rollback for KLP (`patch_epoch <= min_epoch`) vs KMOD (`patch_epoch >= min_epoch`)
    assert!(matches!(
        verify_envelope(&env_bytes, &payload, Some("kernel"), Some(&build_id), 5, &vk1),
        Err(SigError::VerifyFailed(_))
    ));
    let kmod_env = sign_payload(
        &payload,
        "tessera_fs.ko",
        &build_id,
        EnvelopeKind::Kmod,
        5,
        &sk1,
        None,
    )
    .unwrap();
    assert!(verify_envelope(&kmod_env, &payload, Some("tessera_fs.ko"), Some(&build_id), 5, &vk1).is_ok());
    assert!(verify_envelope(&kmod_env, &payload, Some("tessera_fs.ko"), Some(&build_id), 6, &vk1).is_err());

    // Tampered header byte
    let mut bad_epoch = env_bytes;
    bad_epoch[31] ^= 0x01;
    assert!(verify_envelope(&bad_epoch, &payload, None, None, 0, &vk1).is_err());

    // Trailing byte
    let mut trailing = env_bytes.to_vec();
    trailing.push(0);
    assert!(matches!(
        SigEnvelope::from_bytes(&trailing),
        Err(SigError::InvalidEnvelope(_))
    ));

    // Non-zero padding inside fixed target_name field
    let mut dirty_pad = env_bytes;
    dirty_pad[90] = b'X';
    assert!(matches!(
        SigEnvelope::from_bytes(&dirty_pad),
        Err(SigError::InvalidEnvelope(_))
    ));

    // Malformed DER signature
    let mut bad_der = env_bytes;
    bad_der[240] = 0x00;
    assert!(verify_envelope(&bad_der, &payload, None, None, 0, &vk1).is_err());
}

#[test]
fn directory_diff_pic_kmod_and_cli_roundtrip() {
    let dir = TempDir::new().unwrap();
    let base_dir = dir.path().join("base");
    let patched_dir = dir.path().join("patched");
    fs::create_dir_all(base_dir.join("sub")).unwrap();
    fs::create_dir_all(patched_dir.join("sub")).unwrap();

    // Unchanged unit in base & patched
    let u_c = dir.path().join("unchanged.c");
    fs::write(&u_c, "int keep_me(int x) { return x + 5; }\n").unwrap();
    compile_c_arm64_ex(&u_c, &base_dir.join("unchanged.o"), true, true, true);
    compile_c_arm64_ex(&u_c, &patched_dir.join("unchanged.o"), true, true, true);

    // Modified unit in subdirectory (`-fPIC` kmod style)
    let m_base_c = dir.path().join("mod_base.c");
    let m_patched_c = dir.path().join("mod_patched.c");
    fs::write(
        &m_base_c,
        r#"
static volatile int s_state = 11;
int g_kmod_counter = 23;
int kmod_entry(int x) { s_state += 1; return x + s_state + g_kmod_counter; }
"#,
    )
    .unwrap();
    fs::write(
        &m_patched_c,
        r#"
static volatile int s_state = 11;
int g_kmod_counter = 23;
int kmod_entry(int x) { s_state += 2; return x * 2 + s_state + g_kmod_counter; }
"#,
    )
    .unwrap();
    compile_c_arm64_ex(&m_base_c, &base_dir.join("sub/mod.o"), true, true, true);
    compile_c_arm64_ex(&m_patched_c, &patched_dir.join("sub/mod.o"), true, true, true);

    let target_ko = dir.path().join("tessera_fs.ko");
    let ld_lld = find_ld_lld().unwrap();
    let link_out = Command::new(&ld_lld)
        .arg("-m")
        .arg("aarch64elf")
        .arg("-Bshareable")
        .arg("-znotext")
        .arg("-znorelro")
        .arg("--build-id=sha1")
        .arg(base_dir.join("unchanged.o"))
        .arg(base_dir.join("sub/mod.o"))
        .arg("-o")
        .arg(&target_ko)
        .output()
        .unwrap();
    assert!(
        link_out.status.success(),
        "{}",
        String::from_utf8_lossy(&link_out.stderr)
    );

    let out_klp = dir.path().join("kmod_fix.klp.ko");
    let out_sig = dir.path().join("kmod_fix.sig");
    let key_pem = dir.path().join("boot.key.pem");
    let pub_pem = dir.path().join("boot.pub.pem");

    let secret = SecretKey::from_bytes(&[0x55u8; 32].into()).unwrap();
    fs::write(
        &key_pem,
        secret.to_pkcs8_pem(LineEnding::LF).unwrap().as_str(),
    )
    .unwrap();
    fs::write(
        &pub_pem,
        VerifyingKey::from(&SigningKey::from(&secret))
            .to_public_key_pem(LineEnding::LF)
            .unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_atrium-klp");
    let build_st = Command::new(bin)
        .args([
            "build",
            "--base-dir",
            base_dir.to_str().unwrap(),
            "--patched-dir",
            patched_dir.to_str().unwrap(),
            "--target-elf",
            target_ko.to_str().unwrap(),
            "--target-name",
            "tessera_fs.ko",
            "--name",
            "tessera-fix-1",
            "--output",
            out_klp.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        build_st.status.success(),
        "cli build failed: {}",
        String::from_utf8_lossy(&build_st.stderr)
    );

    let sign_st = Command::new(bin)
        .args([
            "sign",
            "--patch",
            out_klp.to_str().unwrap(),
            "--target-elf",
            target_ko.to_str().unwrap(),
            "--target-name",
            "tessera_fs.ko",
            "--key",
            key_pem.to_str().unwrap(),
            "--epoch",
            "7",
            "--kind",
            "klp",
            "--output",
            out_sig.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        sign_st.status.success(),
        "cli sign failed: {}",
        String::from_utf8_lossy(&sign_st.stderr)
    );

    let verify_st = Command::new(bin)
        .args([
            "verify",
            "--patch",
            out_klp.to_str().unwrap(),
            "--sig",
            out_sig.to_str().unwrap(),
            "--pubkey",
            pub_pem.to_str().unwrap(),
            "--target-elf",
            target_ko.to_str().unwrap(),
            "--target-name",
            "tessera_fs.ko",
            "--min-epoch",
            "6",
        ])
        .output()
        .unwrap();
    assert!(
        verify_st.status.success(),
        "cli verify failed: {}",
        String::from_utf8_lossy(&verify_st.stderr)
    );

    let inspect_st = Command::new(bin).args(["inspect", out_klp.to_str().unwrap()]).output().unwrap();
    assert!(inspect_st.status.success());
    let inspect_out = String::from_utf8_lossy(&inspect_st.stdout);
    assert!(inspect_out.contains("patch_name: tessera-fix-1"));
    assert!(inspect_out.contains("fn='kmod_entry'"));
    assert!(inspect_out.contains("sym='s_state'"), "inspect_out:\n{inspect_out}");
    assert!(inspect_out.contains("sym='g_kmod_counter'"), "inspect_out:\n{inspect_out}");
}

#[test]
fn dwarf_guard_handles_dense_cyclic_structs_in_linear_time() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("cyclic_base.c");
    let patched_ok_c = dir.path().join("cyclic_ok.c");
    let patched_bad_c = dir.path().join("cyclic_bad.c");
    let base_o = dir.path().join("cyclic_base.o");
    let patched_ok_o = dir.path().join("cyclic_ok.o");
    let patched_bad_o = dir.path().join("cyclic_bad.o");

    // 14 mutually-cyclic structs (like FreeBSD vnode/mount/thread/proc/ucred):
    // without memoized named-aggregate worklist extraction, this blows up O(14!).
    let mut header = String::new();
    for i in 0..14 {
        header.push_str(&format!("struct cyc_{i};\n"));
    }
    for i in 0..14 {
        header.push_str(&format!("struct cyc_{i} {{\n  int id;\n"));
        for j in 0..14 {
            header.push_str(&format!("  struct cyc_{j} *ref_{j};\n"));
        }
        header.push_str("  struct { int anon_a; long anon_b; } anon;\n};\n");
    }

    let base_src = format!(
        "{header}\nint cyclic_fn(struct cyc_0 *p) {{ return p->id + p->anon.anon_a + 1; }}\n"
    );
    let ok_src = format!(
        "{header}\nint cyclic_fn(struct cyc_0 *p) {{ return p->id + p->anon.anon_a + 2; }}\n"
    );
    let bad_header = header.replacen(
        "struct cyc_13 {\n  int id;",
        "struct cyc_13 {\n  long extra_abi_break;\n  int id;",
        1,
    );
    let bad_src = format!(
        "{bad_header}\nint cyclic_fn(struct cyc_0 *p) {{ return p->id + p->anon.anon_a + 2; }}\n"
    );

    fs::write(&base_c, base_src).unwrap();
    fs::write(&patched_ok_c, ok_src).unwrap();
    fs::write(&patched_bad_c, bad_src).unwrap();

    compile_c_arm64(&base_c, &base_o, true, true);
    compile_c_arm64(&patched_ok_c, &patched_ok_o, true, true);
    compile_c_arm64(&patched_bad_c, &patched_bad_o, true, true);

    let start = std::time::Instant::now();
    let ok_diff = diff_objects(&base_o, &patched_ok_o).expect("dense cyclic graph must succeed quickly");
    assert!(
        start.elapsed().as_secs_f32() < 5.0,
        "cyclic DWARF check took too long: {:?}",
        start.elapsed()
    );
    assert_eq!(ok_diff.changed_functions.len(), 1);

    let err = diff_objects(&base_o, &patched_bad_o).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("ABI/struct layout changed for") && msg.contains("cyc_13"),
        "expected nested cyclic struct ABI error, got: {msg}"
    );
}

fn compile_c_x86_64_ex(
    src: &Path,
    obj: &Path,
    patchable: bool,
    dwarf: bool,
    pic: bool,
    ibt: bool,
) {
    let clang = find_clang();
    let mut cmd = Command::new(&clang);
    cmd.arg("--target=x86_64-unknown-freebsd16")
        .arg("-O2")
        .arg("-ffunction-sections")
        .arg("-fdata-sections");
    if pic {
        cmd.arg("-fPIC");
    } else {
        cmd.arg("-mcmodel=kernel");
    }
    if ibt {
        cmd.arg("-fcf-protection=branch");
    }
    if dwarf {
        cmd.arg("-gdwarf-4");
    }
    if patchable {
        cmd.arg("-fpatchable-function-entry=5,0");
    }
    let out = cmd
        .arg("-c")
        .arg(src)
        .arg("-o")
        .arg(obj)
        .output()
        .expect("run clang");
    assert!(
        out.status.success(),
        "clang x86_64 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn compile_c_x86_64(src: &Path, obj: &Path, patchable: bool, dwarf: bool) {
    compile_c_x86_64_ex(src, obj, patchable, dwarf, false, false);
}

fn link_target_elf_x86_64(obj: &Path, target_elf: &Path) {
    let ld_lld = find_ld_lld().expect("find ld.lld");
    let out = Command::new(&ld_lld)
        .arg("-m")
        .arg("elf_x86_64_fbsd")
        .arg("--build-id=sha1")
        .arg("-e")
        .arg("target_fn")
        .arg(obj)
        .arg("-o")
        .arg(target_elf)
        .output()
        .expect("run ld.lld");
    assert!(
        out.status.success(),
        "ld.lld x86_64 target link failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn x86_64_c_fixture_build_and_sign_verify() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("base.c");
    let patched_c = dir.path().join("patched.c");
    let base_o = dir.path().join("base.o");
    let patched_o = dir.path().join("patched.o");
    let target_elf = dir.path().join("kernel");
    let out_klp = dir.path().join("fix_x86.klp.ko");
    let out_sig = dir.path().join("fix_x86.sig");
    let key_pem = dir.path().join("boot.key.pem");
    let pub_pem = dir.path().join("boot.pub.pem");

    let base_src = r#"
struct widget {
    int id;
    long flags;
};

int g_counter = 13;

__attribute__((noinline))
static int unchanged_static_helper(int x) {
    return x * 5 + 3;
}

__attribute__((noinline))
int target_fn(struct widget *w) {
    return unchanged_static_helper(w->id) + g_counter + (int)w->flags;
}
"#;

    let patched_src = r#"
struct widget {
    int id;
    long flags;
};

int g_counter = 13;

__attribute__((noinline))
static int unchanged_static_helper(int x) {
    return x * 5 + 3;
}

__attribute__((noinline))
int target_fn(struct widget *w) {
    const char *msg = "patched-x86-v2";
    return unchanged_static_helper(w->id) + g_counter + (int)w->flags + (int)msg[w->id & 3];
}
"#;

    fs::write(&base_c, base_src).unwrap();
    fs::write(&patched_c, patched_src).unwrap();
    compile_c_x86_64(&base_c, &base_o, true, true);
    compile_c_x86_64(&patched_c, &patched_o, true, true);
    link_target_elf_x86_64(&base_o, &target_elf);

    let bin = env!("CARGO_BIN_EXE_atrium-klp");

    // Autodetect architecture from --target-elf e_machine
    let build_auto = Command::new(bin)
        .args([
            "build",
            "--base-dir",
            base_o.to_str().unwrap(),
            "--patched-dir",
            patched_o.to_str().unwrap(),
            "--target-elf",
            target_elf.to_str().unwrap(),
            "--target-name",
            "kernel",
            "--name",
            "fix-x86-1",
            "--output",
            out_klp.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        build_auto.status.success(),
        "x86_64 autodetect build failed: {}",
        String::from_utf8_lossy(&build_auto.stderr)
    );
    assert!(
        String::from_utf8_lossy(&build_auto.stdout).contains("arch=x86_64"),
        "expected arch=x86_64 in stdout: {}",
        String::from_utf8_lossy(&build_auto.stdout)
    );

    // Mismatched --arch aarch64 must fail closed
    let bad_arch = Command::new(bin)
        .args([
            "build",
            "--arch",
            "aarch64",
            "--base-dir",
            base_o.to_str().unwrap(),
            "--patched-dir",
            patched_o.to_str().unwrap(),
            "--target-elf",
            target_elf.to_str().unwrap(),
            "--target-name",
            "kernel",
            "--output",
            out_klp.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_arch.status.success());

    let klp_bytes = fs::read(&out_klp).unwrap();
    let elf = ElfFile64::<LittleEndian>::parse(klp_bytes.as_slice()).unwrap();
    assert_eq!(elf.elf_header().e_type(LittleEndian), object::elf::ET_DYN);
    assert_eq!(
        elf.elf_header().e_machine(LittleEndian),
        object::elf::EM_X86_64
    );

    let funcs_sec = elf.section_by_name(KLP_FUNCS_SEC).expect(".klp.funcs");
    let fd = KlpFuncDesc::from_le_bytes(funcs_sec.data().unwrap()).unwrap();
    assert_eq!(read_cstr(&fd.target_obj), "kernel");
    assert_eq!(read_cstr(&fd.old_name), "target_fn");
    assert!(fd.old_size >= 6);
    assert!(fd.new_size >= 6);

    let reloc_sec = elf.section_by_name(KLP_RELOC_SEC).expect(".klp.reloc");
    let relocs: Vec<KlpRelocDesc> = reloc_sec
        .data()
        .unwrap()
        .chunks_exact(224)
        .map(|c| KlpRelocDesc::from_le_bytes(c).unwrap())
        .collect();
    assert!(
        relocs
            .iter()
            .any(|r| read_cstr(&r.sym_name) == "unchanged_static_helper" && r.sympos >= 1),
        "expected static helper in .klp.reloc: {relocs:?}"
    );
    assert!(
        relocs.iter().any(|r| read_cstr(&r.sym_name) == "g_counter"),
        "expected g_counter in .klp.reloc: {relocs:?}"
    );
    assert!(
        relocs
            .iter()
            .any(|r| read_cstr(&r.target_obj) == "__klp_self__"),
        "expected __klp_self__ rodata reloc in .klp.reloc: {relocs:?}"
    );

    let secret = SecretKey::from_bytes(&[0x66u8; 32].into()).unwrap();
    fs::write(&key_pem, secret.to_pkcs8_pem(LineEnding::LF).unwrap().as_str()).unwrap();
    fs::write(
        &pub_pem,
        VerifyingKey::from(&SigningKey::from(&secret))
            .to_public_key_pem(LineEnding::LF)
            .unwrap(),
    )
    .unwrap();

    let sign_st = Command::new(bin)
        .args([
            "sign",
            "--patch",
            out_klp.to_str().unwrap(),
            "--target-elf",
            target_elf.to_str().unwrap(),
            "--target-name",
            "kernel",
            "--key",
            key_pem.to_str().unwrap(),
            "--epoch",
            "2",
            "--output",
            out_sig.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        sign_st.status.success(),
        "x86_64 sign failed: {}",
        String::from_utf8_lossy(&sign_st.stderr)
    );

    let verify_st = Command::new(bin)
        .args([
            "verify",
            "--patch",
            out_klp.to_str().unwrap(),
            "--sig",
            out_sig.to_str().unwrap(),
            "--pubkey",
            pub_pem.to_str().unwrap(),
            "--target-elf",
            target_elf.to_str().unwrap(),
            "--target-name",
            "kernel",
            "--min-epoch",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        verify_st.status.success(),
        "x86_64 verify failed: {}",
        String::from_utf8_lossy(&verify_st.stderr)
    );
}

#[test]
fn x86_64_dwarf_guard_and_prologue_tests() {
    let dir = TempDir::new().unwrap();
    let base_c = dir.path().join("base.c");
    let patched_c = dir.path().join("patched.c");
    let bad_dwarf_c = dir.path().join("bad_dwarf.c");
    let base_o = dir.path().join("base.o");
    let patched_o = dir.path().join("patched.o");
    let no_patch_o = dir.path().join("nopatch.o");
    let no_dwarf_o = dir.path().join("nodwarf.o");
    let bad_dwarf_o = dir.path().join("bad_dwarf.o");
    let ibt_base_o = dir.path().join("ibt_base.o");
    let ibt_patched_o = dir.path().join("ibt_patched.o");

    fs::write(
        &base_c,
        "struct s { int a; long b; };\nint fn_x86(struct s *p) { return p->a + (int)p->b; }\n",
    )
    .unwrap();
    fs::write(
        &patched_c,
        "struct s { int a; long b; };\nint fn_x86(struct s *p) { return p->a + (int)p->b + 7; }\n",
    )
    .unwrap();
    fs::write(
        &bad_dwarf_c,
        "struct s { int a; int pad; long b; };\nint fn_x86(struct s *p) { return p->a + p->pad + (int)p->b; }\n",
    )
    .unwrap();

    compile_c_x86_64(&base_c, &base_o, true, true);
    compile_c_x86_64(&patched_c, &patched_o, true, true);
    compile_c_x86_64(&bad_dwarf_c, &bad_dwarf_o, true, true);
    compile_c_x86_64(&patched_c, &no_patch_o, false, true);
    compile_c_x86_64(&patched_c, &no_dwarf_o, true, false);

    // 1. DWARF guard rejects struct layout change on x86_64
    let err = diff_objects(&base_o, &bad_dwarf_o).unwrap_err();
    assert!(
        matches!(err, DiffError::DwarfGuard(DwarfGuardError::AbiLayoutChanged { .. })),
        "expected AbiLayoutChanged, got: {err}"
    );

    // 2. Missing -gdwarf-4 fails closed
    let err2 = diff_objects(&base_o, &no_dwarf_o).unwrap_err();
    assert!(
        matches!(
            err2,
            DiffError::DwarfGuard(DwarfGuardError::MissingFunctionDebugInfo(_))
        ),
        "expected MissingFunctionDebugInfo, got: {err2}"
    );

    // 3. Missing -fpatchable-function-entry=5,0 fails closed
    let err3 = diff_objects(&base_o, &no_patch_o).unwrap_err();
    assert!(
        matches!(err3, DiffError::Denylist(DenylistError::BadPrologue(_, _))),
        "expected BadPrologue, got: {err3}"
    );

    // 4. endbr64 + 5-byte NOP (-fcf-protection=branch -fpatchable-function-entry=5,0) passes
    compile_c_x86_64_ex(&base_c, &ibt_base_o, true, true, false, true);
    compile_c_x86_64_ex(&patched_c, &ibt_patched_o, true, true, false, true);
    let ibt_diff = diff_objects(&ibt_base_o, &ibt_patched_o).expect("endbr64 + 5B nop should pass");
    assert_eq!(ibt_diff.changed_functions.len(), 1);
}
