use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opifex-sec-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn opifex_bin() -> &'static str {
    env!("CARGO_BIN_EXE_opifex")
}

#[test]
fn cli_refuses_untrusted_pkcs11_module_paths() {
    let d = tmp("pkcs11");
    let evil_so = d.join("evil.so");
    fs::write(&evil_so, b"not-an-elf").unwrap();
    let key_file = d.join("evil.key");
    fs::write(
        &key_file,
        format!(
            "atrium-token-key = 1\nmodule = {:?}\nserial = \"12345678\"\nid = \"01\"\n",
            evil_so.to_str().unwrap()
        ),
    )
    .unwrap();

    // `opifex token pub <evil.key>` must refuse before dlopen.
    let out = Command::new(opifex_bin())
        .args(["token", "pub", key_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "token pub succeeded unexpectedly");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("allowed system library directory"),
        "expected allowlist error, got: {stderr}"
    );

    // `opifex sign <dir> --key <evil.key>` must also refuse before dlopen.
    let pkg = d.join("pkg");
    fs::create_dir_all(pkg.join("bin")).unwrap();
    fs::write(pkg.join("bin/app"), b"hello").unwrap();
    fs::write(
        pkg.join("atrium.toml"),
        "[app]\nid = \"org.example.app\"\nname = \"App\"\nversion = \"1.0\"\nentry = \"bin/app\"\n",
    )
    .unwrap();
    opifex::app::pack(&pkg, None).unwrap();

    let out = Command::new(opifex_bin())
        .args(["sign", pkg.to_str().unwrap(), "--key", key_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "sign succeeded unexpectedly");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("allowed system library directory"),
        "expected allowlist error, got: {stderr}"
    );
    assert!(!pkg.join("atrium.toml.sig").exists());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn cli_sign_list_and_expect_reject_manifest_grafting() {
    let d = tmp("sign-cli");
    let (sk, _) = portcullis_sig::new_key([12; 32]).unwrap();
    let key_pem = d.join("platform.pem");
    fs::write(&key_pem, &sk).unwrap();

    let pkg_a = d.join("a");
    fs::create_dir_all(pkg_a.join("bin")).unwrap();
    fs::write(pkg_a.join("bin/app"), b"identical-bytes").unwrap();
    fs::write(
        pkg_a.join("atrium.toml"),
        "[app]\nid = \"org.atrium.graftcli\"\nname = \"App\"\nversion = \"1.0\"\nentry = \"bin/app\"\n\n[capabilities]\nnetwork = \"full\"\n",
    )
    .unwrap();
    opifex::app::pack(&pkg_a, None).unwrap();

    let pkg_b = d.join("b");
    fs::create_dir_all(pkg_b.join("bin")).unwrap();
    fs::write(pkg_b.join("bin/app"), b"identical-bytes").unwrap();
    fs::write(
        pkg_b.join("atrium.toml"),
        "[app]\nid = \"org.atrium.graftcli\"\nname = \"App\"\nversion = \"1.0\"\nentry = \"bin/app\"\n",
    )
    .unwrap();
    opifex::app::pack(&pkg_b, None).unwrap();

    // `opifex sign --list <dir>` emits 4 fields: id version content manifest.
    let list_out = Command::new(opifex_bin())
        .args(["sign", "--list", pkg_b.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "sign --list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_str = String::from_utf8(list_out.stdout).unwrap();
    let cols: Vec<&str> = list_str.split_whitespace().collect();
    assert_eq!(cols.len(), 4, "expected 4 columns, got: {list_str:?}");
    assert_eq!(cols[0], "org.atrium.graftcli");
    assert_eq!(cols[1], "1.0");
    assert!(cols[2].starts_with("sha256:"));
    assert!(cols[3].starts_with("sha256:"));

    let expect_file = d.join("expect.txt");
    fs::write(&expect_file, &list_str).unwrap();

    // Even though pkg_a and pkg_b have identical content.index, signing pkg_a
    // against pkg_b's list must fail because atrium.toml differs.
    let sign_out = Command::new(opifex_bin())
        .args([
            "sign",
            pkg_a.to_str().unwrap(),
            "--key",
            key_pem.to_str().unwrap(),
            "--expect",
            expect_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!sign_out.status.success(), "sign --expect accepted grafted manifest");
    let stderr = String::from_utf8_lossy(&sign_out.stderr);
    assert!(stderr.contains("manifest differs"), "got: {stderr}");
    assert!(!pkg_a.join("atrium.toml.sig").exists());

    // Matching pkg_b against its own list succeeds.
    let ok_out = Command::new(opifex_bin())
        .args([
            "sign",
            pkg_b.to_str().unwrap(),
            "--key",
            key_pem.to_str().unwrap(),
            "--expect",
            expect_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "sign --expect on matching package failed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(pkg_b.join("atrium.toml.sig").is_file());

    let _ = fs::remove_dir_all(&d);
}
