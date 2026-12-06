//! Integration tests for `opifex catalog add --source` and `opifex source <id>`
//! (`docs/spec/opifex.md` §10.5, `docs/spec/fabrica.md` §5).

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use opifex_catalog as oc;

const OPIFEX_BIN: &str = env!("CARGO_BIN_EXE_opifex");

struct KeyPair {
    sk: String,
    pk: String,
}

fn gen_key(seed: u8) -> KeyPair {
    let (sk, pk) = portcullis_sig::new_key([seed; 32]).unwrap();
    KeyPair { sk, pk }
}

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opifex-source-rebuild-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&d)
        .unwrap();
    d
}

fn run_opifex(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(OPIFEX_BIN);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn opifex")
}

struct CatalogFixture {
    dir: PathBuf,
    cat_dir: PathBuf,
    cat_key_path: PathBuf,
    plat_key_path: PathBuf,
    plat: KeyPair,
}

fn setup_catalog(tag: &str) -> CatalogFixture {
    let dir = tmp_dir(tag);
    let cat_dir = dir.join("cat");
    let keys_dir = dir.join("keys");
    fs::create_dir_all(&cat_dir).unwrap();
    fs::create_dir_all(&keys_dir).unwrap();

    let (r1, r2, cat_k, plat_k) = (gen_key(11), gen_key(12), gen_key(13), gen_key(14));
    let root_text = format!(
        "schema = \"{}\"\nname = \"Atrium\"\nversion = 1\nexpires = 4000000000\nthreshold = 1\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\n",
        oc::ROOT_SCHEMA, r1.pk, r2.pk, cat_k.pk, plat_k.pk
    );
    fs::write(cat_dir.join(oc::ROOT), &root_text).unwrap();
    fs::write(
        cat_dir.join(oc::ROOT_SIG),
        oc::sign_root(&root_text, &r1.sk, &r1.pk).unwrap(),
    )
    .unwrap();

    let cat_key_path = keys_dir.join("catalog.pem");
    let plat_key_path = keys_dir.join("platform.pem");
    fs::write(&cat_key_path, &cat_k.sk).unwrap();
    fs::write(&plat_key_path, &plat_k.sk).unwrap();

    CatalogFixture {
        dir,
        cat_dir,
        cat_key_path,
        plat_key_path,
        plat: plat_k,
    }
}

fn build_signed_pkg(base: &Path, id: &str, version: &str, signer: &KeyPair) -> (PathBuf, PathBuf) {
    let pkg = base.join(format!("pkg-{id}-{version}"));
    fs::create_dir_all(pkg.join("bin")).unwrap();
    let bin = pkg.join("bin/app");
    fs::write(&bin, format!("#!/bin/sh\necho {id}-{version}\n")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = format!(
        "[app]\nid = \"{id}\"\nname = \"Test App\"\nversion = \"{version}\"\nentry = \"bin/app\"\n\n\
         [bundle]\narches = [\"aarch64\", \"amd64\"]\n"
    );
    fs::write(pkg.join("atrium.toml"), manifest).unwrap();
    opifex::app::pack(&pkg, Some(&signer.sk)).unwrap();

    let archive_bytes = opifex::archive::pack(&pkg).unwrap();
    let archive_path = base.join(format!("{id}-{version}.insula"));
    fs::write(&archive_path, &archive_bytes).unwrap();
    (pkg, archive_path)
}

fn sample_provenance(commit_byte: &str, epoch: u64) -> oc::SourceProvenance {
    oc::SourceProvenance {
        url: "https://github.com/atrium-os/atrium.git".into(),
        commit: commit_byte.repeat(20),
        archive_sha256: String::new(),
        lock_sha256: "ab".repeat(32),
        toolchains: vec!["rust@1.91.0".into(), "c-dev@2026.11".into()],
        build_kind: "cargo".into(),
        subdir: "portcullis/opifex".into(),
        vendor_url: "https://releases.atrium-os.example/vendor/opifex-1.0.tar.gz".into(),
        vendor_sha256: "cd".repeat(32),
        source_date_epoch: epoch,
    }
}

fn write_fake_fabrica(dir: &Path, args_out: &Path, rel_copy: &Path, modes_out: &Path) -> PathBuf {
    let bin = dir.join("fake-fabrica");
    let script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         : > \"{args}\"\n\
         for a in \"$@\"; do\n\
           printf '%s\\n' \"$a\" >> \"{args}\"\n\
         done\n\
         REL_FILE=\"$2\"\n\
         REL_DIR=$(dirname \"$REL_FILE\")\n\
         cp \"$REL_FILE\" \"{rel}\"\n\
         DIR_MODE=$(stat -c '%a' \"$REL_DIR\" 2>/dev/null || stat -f '%Lp' \"$REL_DIR\")\n\
         FILE_MODE=$(stat -c '%a' \"$REL_FILE\" 2>/dev/null || stat -f '%Lp' \"$REL_FILE\")\n\
         printf 'dir=%s\\nfile=%s\\npath=%s\\n' \"$DIR_MODE\" \"$FILE_MODE\" \"$REL_FILE\" > \"{modes}\"\n\
         if [ \"${{FAKE_FABRICA_FAIL:-0}}\" = \"1\" ]; then\n\
           echo 'fabrica: simulated failure' >&2\n\
           exit 42\n\
         fi\n\
         echo \"fabrica: verified match from fake-fabrica\"\n",
        args = args_out.display(),
        rel = rel_copy.display(),
        modes = modes_out.display(),
    );
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn catalog_add_with_source_persists_through_sync() {
    let fx = setup_catalog("add-sync");
    let (pkg1, arc1) = build_signed_pkg(&fx.dir, "org.atrium.srctest", "1.0.0", &fx.plat);
    let (pkg2, arc2) = build_signed_pkg(&fx.dir, "org.atrium.srctest", "2.0.0", &fx.plat);

    let prov = sample_provenance("1a", 1_796_572_800);
    let prov_path = fx.dir.join("provenance.toml");
    fs::write(&prov_path, prov.canonical_toml().unwrap()).unwrap();

    // 1. Add v1.0.0 WITH --source.
    let out = run_opifex(
        &[
            "catalog",
            "add",
            fx.cat_dir.to_str().unwrap(),
            pkg1.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--archive",
            arc1.to_str().unwrap(),
            "--url",
            "https://cdn.example.org/org.atrium.srctest-1.0.0.insula",
            "--source",
            prov_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "catalog add --source failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Add v2.0.0 WITHOUT --source (backward compatibility).
    let out = run_opifex(
        &[
            "catalog",
            "add",
            fx.cat_dir.to_str().unwrap(),
            pkg2.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--archive",
            arc2.to_str().unwrap(),
            "--url",
            "https://cdn.example.org/org.atrium.srctest-2.0.0.insula",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "catalog add without --source failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Sign head and sync via CLI.
    let out = run_opifex(
        &[
            "catalog",
            "head",
            fx.cat_dir.to_str().unwrap(),
            "--key",
            fx.cat_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "catalog head failed: {}", String::from_utf8_lossy(&out.stderr));

    let state = fx.dir.join("state");
    let out = run_opifex(
        &[
            "catalog",
            "sync",
            state.to_str().unwrap(),
            "--from",
            fx.cat_dir.to_str().unwrap(),
            "--root",
            fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "catalog sync failed: {}", String::from_utf8_lossy(&out.stderr));

    let local = oc::Client::open(&state).local().unwrap();
    assert_eq!(local.releases.len(), 2);
    let r1 = local
        .releases
        .iter()
        .find(|r| r.id == "org.atrium.srctest" && r.version == "1.0.0")
        .unwrap();
    let r2 = local
        .releases
        .iter()
        .find(|r| r.id == "org.atrium.srctest" && r.version == "2.0.0")
        .unwrap();
    assert_eq!(r1.source.as_ref(), Some(&prov));
    assert_eq!(r2.source, None);
}

#[test]
fn catalog_add_refuses_invalid_or_symlinked_source_without_mutating_log() {
    let fx = setup_catalog("add-refuse");
    let (pkg, arc) = build_signed_pkg(&fx.dir, "org.atrium.badprov", "1.0.0", &fx.plat);

    let add_with_source = |src: &Path| {
        run_opifex(
            &[
                "catalog",
                "add",
                fx.cat_dir.to_str().unwrap(),
                pkg.to_str().unwrap(),
                "--arch",
                "aarch64",
                "--archive",
                arc.to_str().unwrap(),
                "--url",
                "https://cdn.example.org/org.atrium.badprov-1.0.0.insula",
                "--source",
                src.to_str().unwrap(),
            ],
            &[],
        )
    };

    // 1. http:// URL refused.
    let mut bad_url = sample_provenance("2b", 1_796_572_800);
    bad_url.url = "http://insecure.example.org/repo.git".into();
    let http_path = fx.dir.join("http-prov.toml");
    fs::write(&http_path, toml::to_string(&bad_url).unwrap()).unwrap();
    let out = add_with_source(&http_path);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("https://"), "expected https error, got: {stderr}");
    assert!(oc::Log::open(&fx.cat_dir).entries().unwrap().is_empty());

    // 2. Unpaired vendor_url without vendor_sha256 refused.
    let mut unpaired = sample_provenance("2b", 1_796_572_800);
    unpaired.vendor_sha256.clear();
    let unpaired_path = fx.dir.join("unpaired-prov.toml");
    fs::write(&unpaired_path, toml::to_string(&unpaired).unwrap()).unwrap();
    let out = add_with_source(&unpaired_path);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("vendor_sha256"),
        "expected vendor_sha256 pairing error, got: {stderr}"
    );
    assert!(oc::Log::open(&fx.cat_dir).entries().unwrap().is_empty());

    // 3. Symlinked provenance file refused via O_NOFOLLOW.
    let valid_prov = sample_provenance("2b", 1_796_572_800);
    let real_path = fx.dir.join("real-prov.toml");
    fs::write(&real_path, valid_prov.canonical_toml().unwrap()).unwrap();
    let link_path = fx.dir.join("link-prov.toml");
    std::os::unix::fs::symlink(&real_path, &link_path).unwrap();
    let out = add_with_source(&link_path);
    assert!(!out.status.success(), "symlinked --source should be refused");
    assert!(oc::Log::open(&fx.cat_dir).entries().unwrap().is_empty());

    // 4. Oversized provenance file refused before unbounded read.
    let big_path = fx.dir.join("big-prov.toml");
    fs::write(&big_path, " ".repeat(oc::source::MAX_PROVENANCE_TOML_BYTES + 1)).unwrap();
    let out = add_with_source(&big_path);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("limit"), "expected size limit error, got: {stderr}");
    assert!(oc::Log::open(&fx.cat_dir).entries().unwrap().is_empty());

    // 5. Duplicate --source flag refused.
    let out = run_opifex(
        &[
            "catalog",
            "add",
            fx.cat_dir.to_str().unwrap(),
            pkg.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--archive",
            arc.to_str().unwrap(),
            "--url",
            "https://cdn.example.org/org.atrium.badprov-1.0.0.insula",
            "--source",
            real_path.to_str().unwrap(),
            "--source",
            real_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("at most once"), "got: {stderr}");
    assert!(oc::Log::open(&fx.cat_dir).entries().unwrap().is_empty());
}

#[test]
fn opifex_source_refuses_missing_provenance_yanked_and_bad_args() {
    let fx = setup_catalog("src-missing");
    let (pkg_nosrc, arc_nosrc) = build_signed_pkg(&fx.dir, "org.atrium.nosrc", "1.0.0", &fx.plat);
    let (pkg_yank, arc_yank) = build_signed_pkg(&fx.dir, "org.atrium.yanked", "1.0.0", &fx.plat);

    let prov_path = fx.dir.join("prov.toml");
    fs::write(&prov_path, sample_provenance("3c", 1_796_572_800).canonical_toml().unwrap()).unwrap();

    // Publish nosrc (no --source) and yanked (with --source, then yanked).
    assert!(run_opifex(
        &[
            "catalog", "add", fx.cat_dir.to_str().unwrap(), pkg_nosrc.to_str().unwrap(),
            "--arch", "aarch64", "--archive", arc_nosrc.to_str().unwrap(),
            "--url", "https://cdn.example.org/nosrc.insula",
        ],
        &[],
    ).status.success());
    assert!(run_opifex(
        &[
            "catalog", "add", fx.cat_dir.to_str().unwrap(), pkg_yank.to_str().unwrap(),
            "--arch", "aarch64", "--archive", arc_yank.to_str().unwrap(),
            "--url", "https://cdn.example.org/yanked.insula",
            "--source", prov_path.to_str().unwrap(),
        ],
        &[],
    ).status.success());
    assert!(run_opifex(
        &[
            "catalog", "yank", fx.cat_dir.to_str().unwrap(), "org.atrium.yanked", "1.0.0",
            "--reason", "broken", "--key", fx.plat_key_path.to_str().unwrap(),
        ],
        &[],
    ).status.success());
    assert!(run_opifex(
        &["catalog", "head", fx.cat_dir.to_str().unwrap(), "--key", fx.cat_key_path.to_str().unwrap()],
        &[],
    ).status.success());

    let state = fx.dir.join("state");
    assert!(run_opifex(
        &[
            "catalog", "sync", state.to_str().unwrap(),
            "--from", fx.cat_dir.to_str().unwrap(),
            "--root", fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    ).status.success());

    let args_log = fx.dir.join("never-called.log");
    let rel_copy = fx.dir.join("never-rel.toml");
    let modes_log = fx.dir.join("never-modes.log");
    let fake_fabrica = write_fake_fabrica(&fx.dir, &args_log, &rel_copy, &modes_log);
    let src_dir = fx.dir.join("src");
    let out_dir = fx.dir.join("out");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    // Release without source fails closed with "source not published".
    let out = run_opifex(
        &[
            "source", "org.atrium.nosrc",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", fake_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("source not published"), "got: {stderr}");
    assert!(!args_log.exists(), "fabrica must not run when source is missing");

    // Yanked release fails closed (both implicit latest and explicit --version).
    for extra in [&[][..], &["--version", "1.0.0"][..]] {
        let mut argv = vec![
            "source", "org.atrium.yanked",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", fake_fabrica.to_str().unwrap(),
        ];
        argv.extend_from_slice(extra);
        let out = run_opifex(&argv, &[]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("yanked"), "got: {stderr}");
    }

    // dev. id, invalid --arch, and invalid --dev-tag fail closed.
    let out = run_opifex(
        &[
            "source", "dev.local.app",
            "--state", state.to_str().unwrap(),
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("dev."));

    let out = run_opifex(
        &[
            "source", "org.atrium.nosrc",
            "--state", state.to_str().unwrap(),
            "--arch", "riscv64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("aarch64 or amd64"));

    let out = run_opifex(
        &[
            "source", "org.atrium.nosrc",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--dev-tag", "-badtag",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--dev-tag"));
}

#[test]
fn opifex_source_delegates_validated_release_toml_and_cleans_up_temp() {
    let fx = setup_catalog("src-delegate");
    let (pkg1, arc1) = build_signed_pkg(&fx.dir, "org.atrium.repro", "1.0.0", &fx.plat);
    let (pkg2, arc2) = build_signed_pkg(&fx.dir, "org.atrium.repro", "2.0.0", &fx.plat);

    let prov1 = sample_provenance("11", 1_796_000_000);
    let prov2 = sample_provenance("22", 1_796_572_800);
    let prov1_path = fx.dir.join("prov1.toml");
    let prov2_path = fx.dir.join("prov2.toml");
    fs::write(&prov1_path, prov1.canonical_toml().unwrap()).unwrap();
    fs::write(&prov2_path, prov2.canonical_toml().unwrap()).unwrap();

    for (pkg, arc, url, prov_p) in [
        (&pkg1, &arc1, "https://cdn.example.org/repro-1.0.0.insula", &prov1_path),
        (&pkg2, &arc2, "https://cdn.example.org/repro-2.0.0.insula", &prov2_path),
    ] {
        let out = run_opifex(
            &[
                "catalog", "add", fx.cat_dir.to_str().unwrap(), pkg.to_str().unwrap(),
                "--arch", "aarch64", "--archive", arc.to_str().unwrap(),
                "--url", url, "--source", prov_p.to_str().unwrap(),
            ],
            &[],
        );
        assert!(out.status.success(), "add failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(run_opifex(
        &["catalog", "head", fx.cat_dir.to_str().unwrap(), "--key", fx.cat_key_path.to_str().unwrap()],
        &[],
    ).status.success());

    // Direct state layout (<state>/catalog.toml) and daemon state layout (<daemon_state>/catalog/catalog.toml).
    let state = fx.dir.join("state");
    assert!(run_opifex(
        &[
            "catalog", "sync", state.to_str().unwrap(),
            "--from", fx.cat_dir.to_str().unwrap(),
            "--root", fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    ).status.success());

    let daemon_state = fx.dir.join("daemon-state");
    let daemon_cat_state = daemon_state.join("catalog");
    assert!(run_opifex(
        &[
            "catalog", "sync", daemon_cat_state.to_str().unwrap(),
            "--from", fx.cat_dir.to_str().unwrap(),
            "--root", fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    ).status.success());

    let args_log = fx.dir.join("args.log");
    let rel_copy = fx.dir.join("captured-release.toml");
    let modes_log = fx.dir.join("modes.log");
    let fake_fabrica = write_fake_fabrica(&fx.dir, &args_log, &rel_copy, &modes_log);

    let src_dir = fx.dir.join("src");
    let vendor_dir = fx.dir.join("vendor");
    let out_dir = fx.dir.join("out");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&vendor_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    // 1. Default latest version (2.0.0) with all optional flags forwarded.
    let out = run_opifex(
        &[
            "source", "org.atrium.repro",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--vendor-dir", vendor_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--dev-tag", "custom1",
            "--enforce-license",
            "--fabrica", fake_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "opifex source failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("fabrica: verified match"));

    let forwarded: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(forwarded.len(), 11, "forwarded args: {forwarded:?}");
    assert_eq!(forwarded[0], "rebuild-release");
    let tmp_rel_path = PathBuf::from(&forwarded[1]);
    assert_eq!(forwarded[2], "--source-dir");
    assert_eq!(forwarded[3], src_dir.to_str().unwrap());
    assert_eq!(forwarded[4], "--vendor-dir");
    assert_eq!(forwarded[5], vendor_dir.to_str().unwrap());
    assert_eq!(forwarded[6], "--out");
    assert_eq!(forwarded[7], out_dir.to_str().unwrap());
    assert_eq!(forwarded[8], "--dev-tag");
    assert_eq!(forwarded[9], "custom1");
    assert_eq!(forwarded[10], "--enforce-license");

    // Temp release file & private 0700 directory must be cleaned up on exit, and had 0700 / 0600 modes.
    let modes = fs::read_to_string(&modes_log).unwrap();
    assert!(modes.contains("dir=700\n"), "temp dir must be 0700: {modes}");
    assert!(modes.contains("file=600\n"), "temp release file must be 0600: {modes}");
    assert!(!tmp_rel_path.exists(), "temp release file leaked: {}", tmp_rel_path.display());
    assert!(
        !tmp_rel_path.parent().unwrap().exists(),
        "temp release dir leaked: {}",
        tmp_rel_path.parent().unwrap().display()
    );

    let captured: oc::Release =
        toml::from_str(&fs::read_to_string(&rel_copy).unwrap()).unwrap();
    assert_eq!(captured.id, "org.atrium.repro");
    assert_eq!(captured.version, "2.0.0");
    assert_eq!(captured.arch, "aarch64");
    assert_eq!(captured.source.as_ref(), Some(&prov2));

    // 2. Explicit --version 1.0.0 via OPIFEX_STATE daemon layout (<state>/catalog/catalog.toml).
    let out = run_opifex(
        &[
            "source", "org.atrium.repro",
            "--arch", "aarch64",
            "--version", "1.0.0",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", fake_fabrica.to_str().unwrap(),
        ],
        &[("OPIFEX_STATE", daemon_state.to_str().unwrap())],
    );
    assert!(
        out.status.success(),
        "opifex source via OPIFEX_STATE failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let forwarded_v1: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(forwarded_v1.len(), 6, "v1 forwarded args: {forwarded_v1:?}");
    assert_eq!(forwarded_v1[0], "rebuild-release");
    assert_eq!(forwarded_v1[2], "--source-dir");
    assert_eq!(forwarded_v1[4], "--out");
    let captured_v1: oc::Release =
        toml::from_str(&fs::read_to_string(&rel_copy).unwrap()).unwrap();
    assert_eq!(captured_v1.version, "1.0.0");
    assert_eq!(captured_v1.source.as_ref(), Some(&prov1));

    // 3. Non-zero exit from fabrica propagates cleanly AND still cleans up temp release dir.
    let out = run_opifex(
        &[
            "source", "org.atrium.repro",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", fake_fabrica.to_str().unwrap(),
        ],
        &[("FAKE_FABRICA_FAIL", "1")],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("exited with status 42"), "got: {stderr}");
    let failed_forwarded: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let failed_tmp = PathBuf::from(&failed_forwarded[1]);
    assert!(!failed_tmp.exists());
    assert!(!failed_tmp.parent().unwrap().exists());
}

#[test]
fn opifex_source_refuses_unsafe_fabrica_binary() {
    let fx = setup_catalog("src-unsafe-bin");
    let (pkg, arc) = build_signed_pkg(&fx.dir, "org.atrium.safe", "1.0.0", &fx.plat);
    let prov_path = fx.dir.join("prov.toml");
    fs::write(&prov_path, sample_provenance("4d", 1_796_572_800).canonical_toml().unwrap()).unwrap();

    assert!(run_opifex(
        &[
            "catalog", "add", fx.cat_dir.to_str().unwrap(), pkg.to_str().unwrap(),
            "--arch", "aarch64", "--archive", arc.to_str().unwrap(),
            "--url", "https://cdn.example.org/safe.insula",
            "--source", prov_path.to_str().unwrap(),
        ],
        &[],
    ).status.success());
    assert!(run_opifex(
        &["catalog", "head", fx.cat_dir.to_str().unwrap(), "--key", fx.cat_key_path.to_str().unwrap()],
        &[],
    ).status.success());
    let state = fx.dir.join("state");
    assert!(run_opifex(
        &[
            "catalog", "sync", state.to_str().unwrap(),
            "--from", fx.cat_dir.to_str().unwrap(),
            "--root", fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    ).status.success());

    let src_dir = fx.dir.join("src");
    let out_dir = fx.dir.join("out");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    let marker = fx.dir.join("pwned.marker");
    let run_with_bin = |bin: &Path| {
        run_opifex(
            &[
                "source", "org.atrium.safe",
                "--state", state.to_str().unwrap(),
                "--arch", "aarch64",
                "--source-dir", src_dir.to_str().unwrap(),
                "--out", out_dir.to_str().unwrap(),
                "--fabrica", bin.to_str().unwrap(),
            ],
            &[],
        )
    };

    // 1. World-writable binary (0777) refused.
    let ww_bin = fx.dir.join("ww-fabrica");
    fs::write(&ww_bin, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    fs::set_permissions(&ww_bin, fs::Permissions::from_mode(0o777)).unwrap();
    let out = run_with_bin(&ww_bin);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable"));
    assert!(!marker.exists());

    // 2. Non-executable binary (0644) refused.
    let noexec_bin = fx.dir.join("noexec-fabrica");
    fs::write(&noexec_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&noexec_bin, fs::Permissions::from_mode(0o644)).unwrap();
    let out = run_with_bin(&noexec_bin);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not executable"));

    // 3. Symlinked binary refused.
    let ok_bin = fx.dir.join("ok-fabrica");
    fs::write(&ok_bin, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    fs::set_permissions(&ok_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let sym_bin = fx.dir.join("sym-fabrica");
    std::os::unix::fs::symlink(&ok_bin, &sym_bin).unwrap();
    let out = run_with_bin(&sym_bin);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlinks"));
    assert!(!marker.exists());

    // 4. Binary inside a world-writable non-sticky directory refused.
    let ww_dir = fx.dir.join("ww-dir");
    fs::create_dir(&ww_dir).unwrap();
    fs::set_permissions(&ww_dir, fs::Permissions::from_mode(0o777)).unwrap();
    let bin_in_ww = ww_dir.join("fabrica");
    fs::write(&bin_in_ww, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    fs::set_permissions(&bin_in_ww, fs::Permissions::from_mode(0o755)).unwrap();
    let out = run_with_bin(&bin_in_ww);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable directory"));
    assert!(!marker.exists());

    // 5. Non-existent binary refused cleanly.
    let missing = fx.dir.join("does-not-exist");
    let out = run_with_bin(&missing);
    assert!(!out.status.success());

    // 6. Malicious `fabrica` placed on $PATH is NEVER searched or executed when --fabrica is omitted.
    let path_dir = fx.dir.join("evil-path");
    fs::create_dir(&path_dir).unwrap();
    let path_fabrica = path_dir.join("fabrica");
    fs::write(&path_fabrica, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    fs::set_permissions(&path_fabrica, fs::Permissions::from_mode(0o755)).unwrap();
    let _ = run_opifex(
        &[
            "source", "org.atrium.safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
        ],
        &[("PATH", path_dir.to_str().unwrap())],
    );
    assert!(!marker.exists(), "opifex source must never execute fabrica from $PATH");

    // 7. Symlinked catalog.toml in --state is refused before invoking fabrica.
    let sym_state = fx.dir.join("sym-state");
    fs::create_dir(&sym_state).unwrap();
    std::os::unix::fs::symlink(state.join(oc::LOCAL), sym_state.join(oc::LOCAL)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.safe",
            "--state", sym_state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_bin.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a regular file"));
    assert!(!marker.exists());

    // 8. Tampered catalog.toml with malformed [release.source] fails closed before invoking fabrica.
    let bad_state = fx.dir.join("bad-state");
    fs::create_dir(&bad_state).unwrap();
    let tampered = fs::read_to_string(state.join(oc::LOCAL))
        .unwrap()
        .replace("https://github.com/", "http://github.com/");
    fs::write(bad_state.join(oc::LOCAL), tampered).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.safe",
            "--state", bad_state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_bin.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("https://"));
    assert!(!marker.exists());
}

fn minimal_elf(tag: u8) -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01".to_vec();
    b.resize(64, 0);
    b.push(tag);
    b
}

fn build_signed_elf_pkg(
    base: &Path,
    id: &str,
    version: &str,
    signer: &KeyPair,
    tag: u8,
) -> (PathBuf, PathBuf) {
    let pkg = base.join(format!("elf-{id}-{version}"));
    let _ = fs::remove_dir_all(&pkg);
    fs::create_dir_all(pkg.join("bin")).unwrap();
    let bin = pkg.join("bin/app");
    fs::write(&bin, minimal_elf(tag)).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = format!(
        "[app]\nid = \"{id}\"\nname = \"Test App\"\nversion = \"{version}\"\nentry = \"bin/app\"\n\n\
         [bundle]\narches = [\"aarch64\", \"amd64\"]\n"
    );
    fs::write(pkg.join("atrium.toml"), manifest).unwrap();
    opifex::app::pack(&pkg, Some(&signer.sk)).unwrap();

    let archive_bytes = opifex::archive::pack(&pkg).unwrap();
    let archive_path = base.join(format!("{id}-{version}-elf.insula"));
    fs::write(&archive_path, &archive_bytes).unwrap();
    (pkg, archive_path)
}

fn build_unsigned_dev_pkg(
    base: &Path,
    dev_id: &str,
    version: &str,
    extra_caps: &str,
    tag: u8,
) -> PathBuf {
    let pkg = base.join(format!("dev-{dev_id}-{version}-{tag}"));
    let _ = fs::remove_dir_all(&pkg);
    fs::create_dir_all(pkg.join("bin")).unwrap();
    let bin = pkg.join("bin/app");
    fs::write(&bin, minimal_elf(tag)).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let entries = opifex::content::index_tree(&pkg).unwrap();
    let idx_text = opifex::content::index_text(&entries);
    let digest = opifex::content::digest_text(&idx_text);
    let caps_block = if extra_caps.is_empty() {
        String::new()
    } else {
        format!("\n[capabilities]\n{extra_caps}\n")
    };
    let manifest = format!(
        "[app]\nid = \"{dev_id}\"\nname = \"Test App\"\nversion = \"{version}\"\nentry = \"bin/app\"\n\n\
         [bundle]\narches = [\"aarch64\", \"amd64\"]\ncontent = \"{digest}\"\n{caps_block}"
    );
    fs::write(pkg.join(opifex::content::CONTENT_INDEX), idx_text).unwrap();
    fs::write(pkg.join(opifex::content::MANIFEST), manifest).unwrap();
    pkg
}

fn setup_fake_sysroot(base: &Path) -> PathBuf {
    let sysroot = base.join("sysroot");
    fs::create_dir_all(sysroot.join("libexec")).unwrap();
    fs::write(sysroot.join("libexec/ld-elf.so.1"), b"fake-rtld").unwrap();
    fs::set_permissions(
        sysroot.join("libexec/ld-elf.so.1"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    sysroot
}

fn write_bundle_emitting_fabrica(dir: &Path, name: &str, src_bundle: &Path) -> PathBuf {
    let bin = dir.join(name);
    let script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         OUT=\"\"\n\
         while [ \"$#\" -gt 0 ]; do\n\
           if [ \"$1\" = \"--out\" ]; then\n\
             shift\n\
             OUT=\"$1\"\n\
           fi\n\
           shift\n\
         done\n\
         mkdir -p \"$OUT\"\n\
         cp -R \"{src}\"/. \"$OUT\"/\n",
        src = src_bundle.display(),
    );
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn sync_single_release_catalog(
    fx: &CatalogFixture,
    pkg: &Path,
    arc: &Path,
    prov: &oc::SourceProvenance,
) -> PathBuf {
    let prov_path = fx.dir.join("prov.toml");
    fs::write(&prov_path, prov.canonical_toml().unwrap()).unwrap();
    let out = run_opifex(
        &[
            "catalog",
            "add",
            fx.cat_dir.to_str().unwrap(),
            pkg.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--archive",
            arc.to_str().unwrap(),
            "--url",
            "https://cdn.example.org/app.insula",
            "--source",
            prov_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "add failed: {}", String::from_utf8_lossy(&out.stderr));
    let out = run_opifex(
        &[
            "catalog",
            "head",
            fx.cat_dir.to_str().unwrap(),
            "--key",
            fx.cat_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "head failed: {}", String::from_utf8_lossy(&out.stderr));
    let state = fx.dir.join("state");
    let out = run_opifex(
        &[
            "catalog",
            "sync",
            state.to_str().unwrap(),
            "--from",
            fx.cat_dir.to_str().unwrap(),
            "--root",
            fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "sync failed: {}", String::from_utf8_lossy(&out.stderr));
    state
}

#[test]
fn opifex_source_forwards_m2_fetch_and_jail_flags_safely() {
    use std::os::unix::net::UnixListener;

    let fx = setup_catalog("m2-flags");
    let (pkg, arc) = build_signed_pkg(&fx.dir, "org.atrium.m2flags", "1.0.0", &fx.plat);
    let state = sync_single_release_catalog(&fx, &pkg, &arc, &sample_provenance("5e", 1_796_572_800));

    let args_log = fx.dir.join("args.log");
    let rel_copy = fx.dir.join("rel.toml");
    let modes_log = fx.dir.join("modes.log");
    let fake_fabrica = write_fake_fabrica(&fx.dir, &args_log, &rel_copy, &modes_log);

    let fetch_bin = fx.dir.join("fake-fetch");
    fs::write(&fetch_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fetch_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let fetch_dir = fx.dir.join("mirror");
    fs::create_dir(&fetch_dir).unwrap();
    let src_dir = fx.dir.join("src");
    fs::create_dir(&src_dir).unwrap();
    let vendor_tar = fx.dir.join("vendor.tar.gz");
    fs::write(&vendor_tar, b"tarball").unwrap();
    let out_dir = fx.dir.join("out");
    fs::create_dir(&out_dir).unwrap();

    let sock_path = fx.dir.join("jaild.sock");
    let _listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    // 1. --source-dir omitted when --fetch-cmd + --fetch-dir are provided.
    let out = run_opifex(
        &[
            "source",
            "org.atrium.m2flags",
            "--state",
            state.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--fetch-cmd",
            fetch_bin.to_str().unwrap(),
            "--fetch-dir",
            fetch_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
            "--keep-work",
            "--jail",
            "--jaild-socket",
            sock_path.to_str().unwrap(),
            "--fabrica",
            fake_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "m2 fetch+jail flags failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let forwarded: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(forwarded[0], "rebuild-release");
    assert!(!forwarded.iter().any(|a| a == "--source-dir"));
    let expected_fetch_bin = fs::canonicalize(&fetch_bin).unwrap();
    let expected_fetch_dir = fs::canonicalize(&fetch_dir).unwrap();
    let expected_sock = fs::canonicalize(&fx.dir).unwrap().join("jaild.sock");
    assert_eq!(
        &forwarded[2..],
        &[
            "--fetch-cmd",
            expected_fetch_bin.to_str().unwrap(),
            "--fetch-dir",
            expected_fetch_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
            "--keep-work",
            "--jail",
            "--jaild-socket",
            expected_sock.to_str().unwrap(),
        ]
    );

    // 2. --fetch-dir alone without --source-dir or --fetch-cmd succeeds.
    let out = run_opifex(
        &[
            "source",
            "org.atrium.m2flags",
            "--state",
            state.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--fetch-dir",
            fetch_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
            "--fabrica",
            fake_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "fetch-dir alone failed: {}", String::from_utf8_lossy(&out.stderr));

    // 3. Combining --source-dir with --fetch-cmd + --vendor-archive forwards all cleanly.
    let out = run_opifex(
        &[
            "source",
            "org.atrium.m2flags",
            "--state",
            state.to_str().unwrap(),
            "--arch",
            "aarch64",
            "--source-dir",
            src_dir.to_str().unwrap(),
            "--vendor-archive",
            vendor_tar.to_str().unwrap(),
            "--fetch-cmd",
            fetch_bin.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
            "--fabrica",
            fake_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(out.status.success(), "combined flags failed: {}", String::from_utf8_lossy(&out.stderr));
    let forwarded: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(forwarded.contains(&"--source-dir".to_string()));
    assert!(forwarded.contains(&"--vendor-archive".to_string()));
    assert!(forwarded.contains(&"--fetch-cmd".to_string()));
}

#[test]
fn opifex_source_refuses_missing_source_and_unsafe_fetch_cmd_socket_root_and_dev_key() {
    use std::os::unix::net::UnixListener;

    let fx = setup_catalog("m2-refuse");
    let (pkg, arc) = build_signed_pkg(&fx.dir, "org.atrium.m2safe", "1.0.0", &fx.plat);
    let state = sync_single_release_catalog(&fx, &pkg, &arc, &sample_provenance("6f", 1_796_572_800));

    let marker = fx.dir.join("ran.marker");
    let ok_fabrica = fx.dir.join("ok-fabrica");
    fs::write(&ok_fabrica, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    fs::set_permissions(&ok_fabrica, fs::Permissions::from_mode(0o755)).unwrap();

    let src_dir = fx.dir.join("src");
    let out_dir = fx.dir.join("out");
    fs::create_dir(&src_dir).unwrap();
    fs::create_dir(&out_dir).unwrap();

    // 1. Neither --source-dir nor --fetch-cmd/--fetch-dir fails closed.
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--source-dir"));
    assert!(!marker.exists());

    // 2. Both --vendor-dir and --vendor-archive refused.
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--vendor-dir", src_dir.to_str().unwrap(),
            "--vendor-archive", out_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("at most one"));

    // 3. Unsafe --fetch-cmd: bare $PATH name, world-writable, non-exec, symlink, world-writable dir.
    let evil_path_dir = fx.dir.join("evil-path");
    fs::create_dir(&evil_path_dir).unwrap();
    let path_fetch = evil_path_dir.join("opifex-fetch");
    fs::write(&path_fetch, format!("#!/bin/sh\ntouch \"{}\"\n", marker.display())).unwrap();
    fs::set_permissions(&path_fetch, fs::Permissions::from_mode(0o755)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--fetch-cmd", "opifex-fetch",
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[("PATH", evil_path_dir.to_str().unwrap())],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("explicit path"));
    assert!(!marker.exists());

    let ww_fetch = fx.dir.join("ww-fetch");
    fs::write(&ww_fetch, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&ww_fetch, fs::Permissions::from_mode(0o777)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--fetch-cmd", ww_fetch.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable"));

    let sym_fetch = fx.dir.join("sym-fetch");
    std::os::unix::fs::symlink(&path_fetch, &sym_fetch).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--fetch-cmd", sym_fetch.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlinks"));

    let noexec_fetch = fx.dir.join("noexec-fetch");
    fs::write(&noexec_fetch, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&noexec_fetch, fs::Permissions::from_mode(0o644)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--fetch-cmd", noexec_fetch.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not executable"));

    // Executable sitting directly inside a sticky world-writable directory (e.g. `/tmp`) is refused.
    let sticky_dir = fx.dir.join("sticky-dir");
    fs::create_dir(&sticky_dir).unwrap();
    fs::set_permissions(&sticky_dir, fs::Permissions::from_mode(0o1777)).unwrap();
    let sticky_bin = sticky_dir.join("sticky-exec");
    fs::write(&sticky_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&sticky_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--fetch-cmd", sticky_bin.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable directory"));
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", sticky_bin.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable directory"));

    // 4. Unsafe --fetch-dir (symlink or world-writable).
    let sym_dir = fx.dir.join("sym-mirror");
    std::os::unix::fs::symlink(&src_dir, &sym_dir).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--fetch-dir", sym_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlinks"));

    // 5. --jaild-socket validation: requires --jail, refuses relative, regular file, symlink, world-writable.
    let sock_path = fx.dir.join("jaild.sock");
    let _listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jaild-socket", sock_path.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires --jail"));

    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jail", "--jaild-socket", "relative.sock",
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("absolute path"));

    let not_a_sock = fx.dir.join("plain.sock");
    fs::write(&not_a_sock, b"not a socket").unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jail", "--jaild-socket", not_a_sock.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a Unix domain socket"));

    let sym_sock = fx.dir.join("sym.sock");
    std::os::unix::fs::symlink(&sock_path, &sym_sock).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jail", "--jaild-socket", sym_sock.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlinks"));

    let ww_sock_path = fx.dir.join("ww.sock");
    let _ww_listener = UnixListener::bind(&ww_sock_path).unwrap();
    fs::set_permissions(&ww_sock_path, fs::Permissions::from_mode(0o666)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jail", "--jaild-socket", ww_sock_path.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable socket"));

    let long_sock = format!("/{}.sock", "a".repeat(110));
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jail", "--jaild-socket", &long_sock,
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("104 byte limit"));

    let ww_sock_dir = fx.dir.join("ww-sock-dir");
    fs::create_dir(&ww_sock_dir).unwrap();
    fs::set_permissions(&ww_sock_dir, fs::Permissions::from_mode(0o777)).unwrap();
    let sock_in_ww = ww_sock_dir.join("j.sock");
    let _ww_dir_listener = UnixListener::bind(&sock_in_ww).unwrap();
    fs::set_permissions(&sock_in_ww, fs::Permissions::from_mode(0o600)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--jail", "--jaild-socket", sock_in_ww.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable directory"));

    // 6. --root / --dev-key require --install, and refuse symlinks / overly broad perms.
    let dev_key_path = fx.dir.join("dev.pem");
    fs::write(&dev_key_path, gen_key(88).sk).unwrap();
    fs::set_permissions(&dev_key_path, fs::Permissions::from_mode(0o600)).unwrap();

    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires --install"));

    // Overly permissive (0644) --dev-key refused.
    let broad_key = fx.dir.join("broad-dev.pem");
    fs::write(&broad_key, gen_key(89).sk).unwrap();
    fs::set_permissions(&broad_key, fs::Permissions::from_mode(0o644)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--install", "--root", fx.dir.join("root").to_str().unwrap(),
            "--dev-key", broad_key.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("permissions too broad"));

    // Symlinked --dev-key refused.
    let sym_key = fx.dir.join("sym-dev.pem");
    std::os::unix::fs::symlink(&dev_key_path, &sym_key).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--install", "--root", fx.dir.join("root").to_str().unwrap(),
            "--dev-key", sym_key.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlinks"));

    // Relative, world-writable, and symlinked --root refused.
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--install", "--root", "relative-root",
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("absolute path"));

    let ww_root = fx.dir.join("ww-root");
    fs::create_dir(&ww_root).unwrap();
    fs::set_permissions(&ww_root, fs::Permissions::from_mode(0o777)).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--install", "--root", ww_root.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("world-writable directory"));

    let sym_root = fx.dir.join("sym-root");
    std::os::unix::fs::symlink(&src_dir, &sym_root).unwrap();
    let out = run_opifex(
        &[
            "source", "org.atrium.m2safe",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dir.to_str().unwrap(),
            "--install", "--root", sym_root.to_str().unwrap(),
            "--fabrica", ok_fabrica.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlinks"));
    assert!(!marker.exists(), "fabrica must never execute when preflight validation fails");
}

#[test]
fn opifex_source_install_verified_match_preserves_publisher_and_refuses_unsigned_or_bad_sig() {
    let fx = setup_catalog("m2-install-match");
    let (pkg, arc) = build_signed_elf_pkg(&fx.dir, "org.atrium.vermatch", "1.0.0", &fx.plat, 1);
    let state = sync_single_release_catalog(&fx, &pkg, &arc, &sample_provenance("7a", 1_796_572_800));
    let sysroot = setup_fake_sysroot(&fx.dir);
    let src_dir = fx.dir.join("src");
    fs::create_dir(&src_dir).unwrap();

    // 1. VerifiedMatch installs under publisher identity and preserves verified signature.
    let root_ok = fx.dir.join("root-ok");
    let out_ok = fx.dir.join("out-ok");
    let fabrica_ok = write_bundle_emitting_fabrica(&fx.dir, "fabrica-ok", &pkg);
    let out = run_opifex(
        &[
            "source", "org.atrium.vermatch",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_ok.to_str().unwrap(),
            "--fabrica", fabrica_ok.to_str().unwrap(),
            "--install",
            "--root", root_ok.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "VerifiedMatch --install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let installed = root_ok.join("apps/org.atrium.vermatch");
    assert!(installed.join("bin/app").is_file());
    assert!(installed.join("libexec/ld-elf.so.1").is_file());
    let installed_man = fs::read(installed.join(opifex::content::MANIFEST)).unwrap();
    let installed_sig_b64 = fs::read_to_string(installed.join(opifex::content::SIG)).unwrap();
    let installed_sig_der = portcullis_sig::sig_from_base64(installed_sig_b64.trim()).unwrap();
    portcullis_sig::verify_one(&installed_man, &installed_sig_der, &fx.plat.pk)
        .expect("installed VerifiedMatch must preserve publisher signature");

    // 2. Missing atrium.toml.sig refuses unsigned install (NEVER falls back to --allow-unsigned).
    let unsigned_src = fx.dir.join("pkg-unsigned");
    fs::create_dir_all(unsigned_src.join("bin")).unwrap();
    fs::copy(pkg.join("bin/app"), unsigned_src.join("bin/app")).unwrap();
    fs::copy(pkg.join(opifex::content::MANIFEST), unsigned_src.join(opifex::content::MANIFEST)).unwrap();
    fs::copy(pkg.join(opifex::content::CONTENT_INDEX), unsigned_src.join(opifex::content::CONTENT_INDEX)).unwrap();
    let fabrica_unsigned = write_bundle_emitting_fabrica(&fx.dir, "fabrica-unsigned", &unsigned_src);
    let root_unsigned = fx.dir.join("root-unsigned");
    let out_unsigned = fx.dir.join("out-unsigned");
    let out = run_opifex(
        &[
            "source", "org.atrium.vermatch",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_unsigned.to_str().unwrap(),
            "--fabrica", fabrica_unsigned.to_str().unwrap(),
            "--install",
            "--root", root_unsigned.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing atrium.toml.sig"));
    assert!(!root_unsigned.join("apps/org.atrium.vermatch").exists());

    // 3. Forged signature signed by a non-catalog key fails closed.
    let rogue_key = gen_key(91);
    let rogue_src = fx.dir.join("pkg-rogue-sig");
    fs::create_dir_all(rogue_src.join("bin")).unwrap();
    fs::copy(pkg.join("bin/app"), rogue_src.join("bin/app")).unwrap();
    fs::copy(pkg.join(opifex::content::MANIFEST), rogue_src.join(opifex::content::MANIFEST)).unwrap();
    fs::copy(pkg.join(opifex::content::CONTENT_INDEX), rogue_src.join(opifex::content::CONTENT_INDEX)).unwrap();
    let man_bytes = fs::read(rogue_src.join(opifex::content::MANIFEST)).unwrap();
    let rogue_sig = portcullis_sig::sign(&man_bytes, &rogue_key.sk).unwrap();
    use base64::Engine;
    fs::write(
        rogue_src.join(opifex::content::SIG),
        base64::engine::general_purpose::STANDARD.encode(rogue_sig) + "\n",
    )
    .unwrap();
    let fabrica_rogue = write_bundle_emitting_fabrica(&fx.dir, "fabrica-rogue", &rogue_src);
    let root_rogue = fx.dir.join("root-rogue");
    let out_rogue = fx.dir.join("out-rogue");
    let out = run_opifex(
        &[
            "source", "org.atrium.vermatch",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_rogue.to_str().unwrap(),
            "--fabrica", fabrica_rogue.to_str().unwrap(),
            "--install",
            "--root", root_rogue.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not verify against catalog signer"));
    assert!(!root_rogue.join("apps/org.atrium.vermatch").exists());

    // 4. Tampered payload file despite valid signature fails closed in app::stage content check.
    let tampered_src = fx.dir.join("pkg-tampered");
    fs::create_dir_all(tampered_src.join("bin")).unwrap();
    fs::write(tampered_src.join("bin/app"), minimal_elf(99)).unwrap();
    fs::set_permissions(tampered_src.join("bin/app"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::copy(pkg.join(opifex::content::MANIFEST), tampered_src.join(opifex::content::MANIFEST)).unwrap();
    fs::copy(pkg.join(opifex::content::CONTENT_INDEX), tampered_src.join(opifex::content::CONTENT_INDEX)).unwrap();
    fs::copy(pkg.join(opifex::content::SIG), tampered_src.join(opifex::content::SIG)).unwrap();
    let fabrica_tampered = write_bundle_emitting_fabrica(&fx.dir, "fabrica-tampered", &tampered_src);
    let root_tampered = fx.dir.join("root-tampered");
    let out_tampered = fx.dir.join("out-tampered");
    let out = run_opifex(
        &[
            "source", "org.atrium.vermatch",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_tampered.to_str().unwrap(),
            "--fabrica", fabrica_tampered.to_str().unwrap(),
            "--install",
            "--root", root_tampered.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not the file"));
    assert!(!root_tampered.join("apps/org.atrium.vermatch").exists());

    // 5. Tampered atrium.toml manifest (even with publisher sig file present) fails closed.
    let mut altered_man = fs::read_to_string(pkg.join(opifex::content::MANIFEST)).unwrap();
    altered_man = altered_man.replace("Test App", "Tampered App");
    let altered_src = fx.dir.join("pkg-altered-man");
    fs::create_dir_all(altered_src.join("bin")).unwrap();
    fs::copy(pkg.join("bin/app"), altered_src.join("bin/app")).unwrap();
    fs::write(altered_src.join(opifex::content::MANIFEST), &altered_man).unwrap();
    fs::copy(pkg.join(opifex::content::CONTENT_INDEX), altered_src.join(opifex::content::CONTENT_INDEX)).unwrap();
    fs::copy(pkg.join(opifex::content::SIG), altered_src.join(opifex::content::SIG)).unwrap();
    let fabrica_altered = write_bundle_emitting_fabrica(&fx.dir, "fabrica-altered", &altered_src);
    let root_altered = fx.dir.join("root-altered");
    let out_altered = fx.dir.join("out-altered");
    let out = run_opifex(
        &[
            "source", "org.atrium.vermatch",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_altered.to_str().unwrap(),
            "--fabrica", fabrica_altered.to_str().unwrap(),
            "--install",
            "--root", root_altered.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not match verified catalog release manifest"));
    assert!(!root_altered.join("apps/org.atrium.vermatch").exists());

    // 6. Symlinked atrium.toml in --out fails closed via read_regular_nofollow.
    let fabrica_sym_man = fx.dir.join("fabrica-sym-man");
    let sym_script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         OUT=\"\"\n\
         while [ \"$#\" -gt 0 ]; do\n\
           if [ \"$1\" = \"--out\" ]; then shift; OUT=\"$1\"; fi\n\
           shift\n\
         done\n\
         mkdir -p \"$OUT/bin\"\n\
         cp \"{pkg}/bin/app\" \"$OUT/bin/app\"\n\
         ln -s \"{pkg}/atrium.toml\" \"$OUT/atrium.toml\"\n\
         cp \"{pkg}/atrium.toml.sig\" \"$OUT/atrium.toml.sig\"\n\
         cp \"{pkg}/content.index\" \"$OUT/content.index\"\n",
        pkg = pkg.display()
    );
    fs::write(&fabrica_sym_man, sym_script).unwrap();
    fs::set_permissions(&fabrica_sym_man, fs::Permissions::from_mode(0o755)).unwrap();
    let root_sym_man = fx.dir.join("root-sym-man");
    let out_sym_man = fx.dir.join("out-sym-man");
    let out = run_opifex(
        &[
            "source", "org.atrium.vermatch",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_sym_man.to_str().unwrap(),
            "--fabrica", fabrica_sym_man.to_str().unwrap(),
            "--install",
            "--root", root_sym_man.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(!root_sym_man.join("apps/org.atrium.vermatch").exists());
}

#[test]
fn opifex_source_install_diverged_never_uses_publisher_identity_and_uses_dev_key_only() {
    let fx = setup_catalog("m2-install-div");
    let (pkg, arc) = build_signed_elf_pkg(&fx.dir, "org.atrium.diverge", "1.0.0", &fx.plat, 2);
    let state = sync_single_release_catalog(&fx, &pkg, &arc, &sample_provenance("8b", 1_796_572_800));
    let sysroot = setup_fake_sysroot(&fx.dir);
    let src_dir = fx.dir.join("src");
    fs::create_dir(&src_dir).unwrap();

    let dev_src = build_unsigned_dev_pkg(&fx.dir, "dev.local.org.atrium.diverge", "1.0.0", "", 3);
    let fabrica_div = write_bundle_emitting_fabrica(&fx.dir, "fabrica-div", &dev_src);

    // 1. Diverged + --install WITHOUT --dev-key: leaves unsigned dev. bundle in --out, prints guidance, installs nothing.
    let root_nokey = fx.dir.join("root-nokey");
    let out_nokey = fx.dir.join("out-nokey");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_nokey.to_str().unwrap(),
            "--fabrica", fabrica_div.to_str().unwrap(),
            "--install",
            "--root", root_nokey.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "Diverged without --dev-key should exit cleanly: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("NOT installed under publisher identity"), "got: {stdout}");
    assert!(stdout.contains("--dev-key"), "got: {stdout}");
    assert!(!out_nokey.join(opifex::content::SIG).exists(), "dev bundle must stay unsigned");
    assert!(!root_nokey.join("apps/org.atrium.diverge").exists());
    assert!(!root_nokey.join("apps/dev.local.org.atrium.diverge").exists());

    // 2. Diverged + --install WITH --dev-key: signs ONLY with dev key and installs ONLY under dev. id.
    let dev_key = gen_key(95);
    let dev_key_path = fx.dir.join("dev-key.pem");
    fs::write(&dev_key_path, &dev_key.sk).unwrap();
    fs::set_permissions(&dev_key_path, fs::Permissions::from_mode(0o600)).unwrap();

    let root_dev = fx.dir.join("root-dev");
    let out_dev = fx.dir.join("out-dev");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_dev.to_str().unwrap(),
            "--fabrica", fabrica_div.to_str().unwrap(),
            "--install",
            "--root", root_dev.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "Diverged with --dev-key failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !root_dev.join("apps/org.atrium.diverge").exists(),
        "diverged build MUST NEVER install under publisher id"
    );
    let installed_dev = root_dev.join("apps/dev.local.org.atrium.diverge");
    assert!(installed_dev.join("bin/app").is_file());
    assert!(installed_dev.join("libexec/ld-elf.so.1").is_file());
    let dev_man = fs::read(installed_dev.join(opifex::content::MANIFEST)).unwrap();
    let dev_sig_b64 = fs::read_to_string(installed_dev.join(opifex::content::SIG)).unwrap();
    let dev_sig_der = portcullis_sig::sig_from_base64(dev_sig_b64.trim()).unwrap();
    portcullis_sig::verify_one(&dev_man, &dev_sig_der, &dev_key.pk)
        .expect("installed dev bundle must verify with dev key");
    assert!(
        portcullis_sig::verify_one(&dev_man, &dev_sig_der, &fx.plat.pk).is_err(),
        "dev bundle signature must NEVER verify as publisher key"
    );
    assert!(out_dev.join(opifex::content::SIG).is_file());

    // 3. Refuses passing ANY key from pinned root.toml / catalog publishers (platform OR catalog key) as --dev-key.
    fs::set_permissions(&fx.plat_key_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&fx.cat_key_path, fs::Permissions::from_mode(0o600)).unwrap();
    for (tag, forbidden_key) in [("pub", &fx.plat_key_path), ("cat", &fx.cat_key_path)] {
        let root_forb = fx.dir.join(format!("root-{tag}-as-dev"));
        let out_forb = fx.dir.join(format!("out-{tag}-as-dev"));
        let out = run_opifex(
            &[
                "source", "org.atrium.diverge",
                "--state", state.to_str().unwrap(),
                "--arch", "aarch64",
                "--source-dir", src_dir.to_str().unwrap(),
                "--out", out_forb.to_str().unwrap(),
                "--fabrica", fabrica_div.to_str().unwrap(),
                "--install",
                "--root", root_forb.to_str().unwrap(),
                "--sysroot", sysroot.to_str().unwrap(),
                "--dev-key", forbidden_key.to_str().unwrap(),
            ],
            &[],
        );
        assert!(!out.status.success(), "{tag} key must be refused as --dev-key");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("must not be a catalog, root, platform, or publisher key"),
            "got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!root_forb.join("apps/dev.local.org.atrium.diverge").exists());
    }

    // 4. Refuses diverged bundle carrying a pre-existing atrium.toml.sig.
    let pre_signed_dev = build_unsigned_dev_pkg(&fx.dir, "dev.local.org.atrium.diverge", "1.0.0", "", 4);
    fs::write(pre_signed_dev.join(opifex::content::SIG), b"stale-sig\n").unwrap();
    let fabrica_presig = write_bundle_emitting_fabrica(&fx.dir, "fabrica-presig", &pre_signed_dev);
    let out_presig = fx.dir.join("out-presig");
    let root_presig = fx.dir.join("root-presig");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_presig.to_str().unwrap(),
            "--fabrica", fabrica_presig.to_str().unwrap(),
            "--install",
            "--root", root_presig.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpectedly carries"));

    // 5. Refuses diverged bundle requesting restricted/system capabilities.
    let priv_dev = build_unsigned_dev_pkg(
        &fx.dir,
        "dev.local.org.atrium.diverge",
        "1.0.0",
        "window-management = true",
        5,
    );
    let fabrica_priv = write_bundle_emitting_fabrica(&fx.dir, "fabrica-priv", &priv_dev);
    let out_priv = fx.dir.join("out-priv");
    let root_priv = fx.dir.join("root-priv");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_priv.to_str().unwrap(),
            "--fabrica", fabrica_priv.to_str().unwrap(),
            "--install",
            "--root", root_priv.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("restricted/system capabilities"));
    assert!(!root_priv.join("apps/dev.local.org.atrium.diverge").exists());

    // 6. Refuses diverged bundle whose dev id does not match expected dev.<tag>.<release.id>.
    let wrong_id_dev = build_unsigned_dev_pkg(&fx.dir, "dev.evil.org.atrium.diverge", "1.0.0", "", 6);
    let fabrica_wrong_id = write_bundle_emitting_fabrica(&fx.dir, "fabrica-wrongid", &wrong_id_dev);
    let out_wrong_id = fx.dir.join("out-wrongid");
    let root_wrong_id = fx.dir.join("root-wrongid");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_wrong_id.to_str().unwrap(),
            "--fabrica", fabrica_wrong_id.to_str().unwrap(),
            "--install",
            "--root", root_wrong_id.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not match expected"));

    // 7. Refuses symlinked manifest entry (even an in-tree symlink) before resolve_runtime.
    let sym_entry_dev = fx.dir.join("dev-sym-entry");
    fs::create_dir_all(sym_entry_dev.join("bin")).unwrap();
    fs::write(sym_entry_dev.join("bin/real"), minimal_elf(9)).unwrap();
    fs::set_permissions(sym_entry_dev.join("bin/real"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("real", sym_entry_dev.join("bin/app")).unwrap();
    let entries = opifex::content::index_tree(&sym_entry_dev).unwrap();
    let idx_text = opifex::content::index_text(&entries);
    let digest = opifex::content::digest_text(&idx_text);
    let sym_manifest = format!(
        "[app]\nid = \"dev.local.org.atrium.diverge\"\nname = \"Test App\"\nversion = \"1.0.0\"\nentry = \"bin/app\"\n\n\
         [bundle]\narches = [\"aarch64\", \"amd64\"]\ncontent = \"{digest}\"\n"
    );
    fs::write(sym_entry_dev.join(opifex::content::CONTENT_INDEX), idx_text).unwrap();
    fs::write(sym_entry_dev.join(opifex::content::MANIFEST), sym_manifest).unwrap();
    // Use `cp -P -R` so the in-tree symlink is preserved into --out.
    let fabrica_sym_entry = fx.dir.join("fabrica-sym-entry");
    let sym_entry_script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         OUT=\"\"\n\
         while [ \"$#\" -gt 0 ]; do\n\
           if [ \"$1\" = \"--out\" ]; then shift; OUT=\"$1\"; fi\n\
           shift\n\
         done\n\
         mkdir -p \"$OUT\"\n\
         cp -P -R \"{src}\"/. \"$OUT\"/\n",
        src = sym_entry_dev.display(),
    );
    fs::write(&fabrica_sym_entry, sym_entry_script).unwrap();
    fs::set_permissions(&fabrica_sym_entry, fs::Permissions::from_mode(0o755)).unwrap();
    let out_sym_entry = fx.dir.join("out-sym-entry");
    let root_sym_entry = fx.dir.join("root-sym-entry");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_sym_entry.to_str().unwrap(),
            "--fabrica", fabrica_sym_entry.to_str().unwrap(),
            "--install",
            "--root", root_sym_entry.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("must be a regular file"),
        "got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out_sym_entry.join(opifex::content::SIG).exists());
    assert!(!root_sym_entry.join("apps/dev.local.org.atrium.diverge").exists());

    // 8. Failed app::commit cleans up staging and does NOT prematurely write --out/atrium.toml.sig.
    let root_commit_fail = fx.dir.join("root-commit-fail");
    let ro_apps = root_commit_fail.join("apps");
    fs::create_dir_all(&ro_apps).unwrap();
    // Make `<root>/apps` read-only so staging completes into `opifex/staging/` and `app::commit` fails on rename.
    fs::set_permissions(&ro_apps, fs::Permissions::from_mode(0o555)).unwrap();
    let out_commit_fail = fx.dir.join("out-commit-fail");
    let out = run_opifex(
        &[
            "source", "org.atrium.diverge",
            "--state", state.to_str().unwrap(),
            "--arch", "aarch64",
            "--source-dir", src_dir.to_str().unwrap(),
            "--out", out_commit_fail.to_str().unwrap(),
            "--fabrica", fabrica_div.to_str().unwrap(),
            "--install",
            "--root", root_commit_fail.to_str().unwrap(),
            "--sysroot", sysroot.to_str().unwrap(),
            "--dev-key", dev_key_path.to_str().unwrap(),
        ],
        &[],
    );
    fs::set_permissions(&ro_apps, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success());
    assert!(
        !out_commit_fail.join(opifex::content::SIG).exists(),
        "--out/atrium.toml.sig must not be written when commit fails"
    );
    let staging_entries: Vec<_> = fs::read_dir(root_commit_fail.join("opifex/staging"))
        .unwrap()
        .collect();
    assert!(
        staging_entries.is_empty(),
        "staging dir must be cleaned up on commit failure: {staging_entries:?}"
    );
}

#[test]
fn daemon_describe_populates_sanitized_source_summary_from_catalog() {
    let fx = setup_catalog("daemon-describe-src");
    let arch = portcullis_toml::layer::host_arch();
    let (pkg_with, arc_with) = build_signed_elf_pkg(&fx.dir, "org.atrium.withsrc", "1.0.0", &fx.plat, 7);
    let (pkg_without, arc_without) = build_signed_elf_pkg(&fx.dir, "org.atrium.nosrcdesc", "1.0.0", &fx.plat, 8);

    let prov = sample_provenance("ab", 1_796_572_800);
    let prov_path = fx.dir.join("prov.toml");
    fs::write(&prov_path, prov.canonical_toml().unwrap()).unwrap();

    assert!(run_opifex(
        &[
            "catalog", "add", fx.cat_dir.to_str().unwrap(), pkg_with.to_str().unwrap(),
            "--arch", arch, "--archive", arc_with.to_str().unwrap(),
            "--url", "https://cdn.example.org/withsrc.insula",
            "--source", prov_path.to_str().unwrap(),
        ],
        &[],
    ).status.success());
    assert!(run_opifex(
        &[
            "catalog", "add", fx.cat_dir.to_str().unwrap(), pkg_without.to_str().unwrap(),
            "--arch", arch, "--archive", arc_without.to_str().unwrap(),
            "--url", "https://cdn.example.org/nosrcdesc.insula",
        ],
        &[],
    ).status.success());
    assert!(run_opifex(
        &["catalog", "head", fx.cat_dir.to_str().unwrap(), "--key", fx.cat_key_path.to_str().unwrap()],
        &[],
    ).status.success());

    let daemon_state = fx.dir.join("daemon-state");
    let daemon_cat = daemon_state.join("catalog");
    assert!(run_opifex(
        &[
            "catalog", "sync", daemon_cat.to_str().unwrap(),
            "--from", fx.cat_dir.to_str().unwrap(),
            "--root", fx.cat_dir.join(oc::ROOT).to_str().unwrap(),
        ],
        &[],
    ).status.success());

    let daemon = opifex::daemon::Daemon {
        root: fx.dir.join("root"),
        state: daemon_state,
        root_toml: fx.cat_dir.join(oc::ROOT),
        check_bin: PathBuf::from(env!("CARGO_BIN_EXE_opifex-check")),
        sandbox: false,
        worker_uid: 0,
        sheet_uid: Some(65042),
        trust: portcullis_trust::Trust::new(fx.dir.join("pubs"), true),
        require_content: true,
        lock: std::sync::Mutex::new(()),
        fetch_cmd: vec![env!("CARGO_BIN_EXE_opifex-fetch").into()],
        fetch_any_cmd: vec![env!("CARGO_BIN_EXE_opifex-fetch").into()],
        catalog_url: "https://cdn.example.org/".into(),
        praeco: None,
        fonts: fx.dir.join("fonts"),
        system: fx.dir.join("sys"),
        sysroot: setup_fake_sysroot(&fx.dir),
        app_registry: fx.dir.join("app-registry"),
    };

    let with_desc = daemon.describe("org.atrium.withsrc", 0).unwrap();
    assert_eq!(
        with_desc.source_summary.as_deref(),
        Some("Source: github.com/atrium-os/atrium@abababababab (cargo)")
    );
    let without_desc = daemon.describe("org.atrium.nosrcdesc", 0).unwrap();
    assert_eq!(without_desc.source_summary, None);
}
