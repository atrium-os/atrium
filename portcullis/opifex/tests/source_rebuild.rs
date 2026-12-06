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
