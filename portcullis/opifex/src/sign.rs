//! `opifex sign`: sign packed manifests away from where they were built
//! (opifex.md §10.4). A signature covers `atrium.toml`, which names its
//! `content.index` by hash, which names every file by hash; so a release
//! built on a remote or cloud machine is signed by copying just its
//! manifests (and indexes) to the machine that holds the platform key,
//! often a hardware token (`opifex token ref`), and copying the
//! `atrium.toml.sig` files back.
//!
//! ```text
//! opifex sign --list <dir>…                       one line per package: id version content manifest
//! opifex sign <dir>… --key <key> [--expect <file>]
//! ```
//!
//! Each `<dir>` holds a packed package's `atrium.toml` and, if it was copied
//! too, its `content.index`, which must then hash to what the manifest
//! names. `--expect` takes `--list` lines from a second, independent build
//! (a reproducible build): a package is signed only if both its content index
//! and its manifest match what that build got, and nothing is signed if any differs.

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::content::{
    digest_text, hex, parse_index, read_optional_regular_nofollow, read_regular_nofollow,
    CONTENT_INDEX, MANIFEST, MAX_INDEX, MAX_MANIFEST, SIG,
};

/// What a manifest says it is: (id, version, content index hash, manifest hash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub id: String,
    pub version: String,
    pub content: String,
    pub manifest: String,
}

impl Package {
    pub fn line(&self) -> String {
        format!("{} {} {} {}", self.id, self.version, self.content, self.manifest)
    }
}

fn plain(digest: &str) -> bool {
    digest.len() == 71
        && digest.starts_with("sha256:")
        && digest[7..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_loaded(dir: &Path) -> Result<(Package, Vec<u8>), String> {
    let what = dir.display().to_string();
    let manifest_bytes = read_regular_nofollow(&dir.join(MANIFEST), MAX_MANIFEST)?;
    let text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| format!("{what}/{MANIFEST}: not UTF-8"))?;
    let desc = opifex_catalog::describe(text).map_err(|e| format!("{what}: {e}"))?;
    if desc.kind == "app" {
        let m = portcullis_toml::Manifest::from_str(text)
            .map_err(|e| format!("{what}/{MANIFEST}: {e:?}"))?;
        let report = portcullis_toml::validate(&m);
        if !report.is_ok() {
            return Err(format!("{what}: invalid manifest: {}", report.errors.join("; ")));
        }
        if portcullis_trust::is_dev(&m.app.id) {
            return Err(format!("{what}: {}: dev. ids are not packed or signed", m.app.id));
        }
    }
    if desc.id.is_empty()
        || desc.version.is_empty()
        || !desc.id.bytes().all(|b| b.is_ascii_graphic())
        || !desc.version.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(format!("{what}: invalid package id or version"));
    }
    let content = desc.content.unwrap_or_default();
    if !plain(&content) {
        return Err(format!(
            "{what}: {} is not packed (no content index named): run opifex pack where it was built",
            desc.id
        ));
    }
    if let Some(idx_bytes) = read_optional_regular_nofollow(&dir.join(CONTENT_INDEX), MAX_INDEX)? {
        let idx_str = std::str::from_utf8(&idx_bytes)
            .map_err(|_| format!("{what}/{CONTENT_INDEX}: not UTF-8"))?;
        if digest_text(idx_str) != content {
            return Err(format!("{what}: {CONTENT_INDEX} is not the one {MANIFEST} names"));
        }
        parse_index(idx_str).map_err(|e| format!("{what}: {e}"))?;
    }
    let manifest = format!("sha256:{}", hex(&Sha256::digest(&manifest_bytes)));
    Ok((
        Package {
            id: desc.id,
            version: desc.version,
            content,
            manifest,
        },
        manifest_bytes,
    ))
}

/// Read and check one packed package folder.
pub fn read(dir: &Path) -> Result<Package, String> {
    read_loaded(dir).map(|(p, _)| p)
}

/// `--expect` lines: id, version, content hash and manifest hash of each
/// package a second build made.
pub fn expected(text: &str) -> Result<Vec<Package>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let [id, version, content, manifest] = parts.as_slice() else {
            return Err(format!(
                "--expect line {}: expected 'id version content manifest' (4 fields)",
                n + 1
            ));
        };
        if !plain(content) {
            return Err(format!(
                "--expect line {}: invalid content digest {:?}",
                n + 1,
                content
            ));
        }
        if !plain(manifest) {
            return Err(format!(
                "--expect line {}: invalid manifest digest {:?}",
                n + 1,
                manifest
            ));
        }
        out.push(Package {
            id: (*id).into(),
            version: (*version).into(),
            content: (*content).into(),
            manifest: (*manifest).into(),
        });
    }
    Ok(out)
}

fn ensure_sig_not_symlink(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir.join(SIG)) {
        Ok(m) if !m.file_type().is_file() => {
            Err(format!("{}/{SIG}: not a regular file", dir.display()))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}/{SIG}: {e}", dir.display())),
    }
}

/// Sign every folder's manifest with `key` (a PEM or a token key file), or
/// none: all are read and checked first, and the exact checked manifest bytes
/// in memory are signed without re-reading from disk.
pub fn sign(dirs: &[&Path], key: &str, expect: Option<&[Package]>) -> Result<Vec<Package>, String> {
    let loaded: Vec<(Package, Vec<u8>)> = dirs.iter().map(|d| read_loaded(d)).collect::<Result<_, _>>()?;
    for d in dirs {
        ensure_sig_not_symlink(d)?;
    }
    if let Some(want) = expect {
        let bad: Vec<String> = loaded
            .iter()
            .filter(|(p, _)| !want.contains(p))
            .map(|(p, _)| match want.iter().find(|w| w.id == p.id && w.version == p.version) {
                Some(w) if w.content != p.content && w.manifest != p.manifest => format!(
                    "{} {}: built as {} (manifest differs: {} vs {}), the other build got {}",
                    p.id, p.version, p.content, p.manifest, w.manifest, w.content
                ),
                Some(w) if w.content != p.content => {
                    format!("{} {}: built as {}, the other build got {}", p.id, p.version, p.content, w.content)
                }
                Some(w) => format!(
                    "{} {}: manifest differs (built as {}, the other build got {})",
                    p.id, p.version, p.manifest, w.manifest
                ),
                None => format!("{} {}: not in the other build's list", p.id, p.version),
            })
            .collect();
        if !bad.is_empty() {
            return Err(format!("nothing signed; the builds differ:\n  {}", bad.join("\n  ")));
        }
    }
    let public = portcullis_sig::public_pem(key).map_err(|e| format!("key: {e:?}"))?;
    for (d, (_, text)) in dirs.iter().zip(&loaded) {
        let sig = portcullis_sig::sign(text, key).map_err(|e| format!("{}: sign: {e:?}", d.display()))?;
        portcullis_sig::verify_one(text, &sig, &public)
            .map_err(|e| format!("{}: the signature doesn't verify: {e:?}", d.display()))?;
        use base64::Engine;
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        ensure_sig_not_symlink(d)?;
        let sig_text = base64::engine::general_purpose::STANDARD.encode(&sig) + "\n";
        let tmp = d.join(format!(".{SIG}.tmp.{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)
            .map_err(|e| format!("{}/{SIG}: {e}", d.display()))?;
        f.write_all(sig_text.as_bytes())
            .map_err(|e| format!("{}/{SIG}: {e}", d.display()))?;
        drop(f);
        std::fs::rename(&tmp, d.join(SIG)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}/{SIG}: {e}", d.display())
        })?;
    }
    Ok(loaded.into_iter().map(|(p, _)| p).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(at: &Path, id: &str, body: &[u8]) -> std::path::PathBuf {
        let d = at.join(id);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::write(d.join("bin/hello"), body).unwrap();
        std::fs::write(d.join(MANIFEST), format!("[app]\nid = \"{id}\"\nname = \"H\"\nversion = \"1.0\"\nentry = \"bin/hello\"\n")).unwrap();
        crate::app::pack(&d, None).unwrap();
        d
    }

    #[test]
    fn signs_manifests_built_elsewhere() {
        let t = std::env::temp_dir().join(format!("opifex-sign-{}", std::process::id()));
        let (sk, pk) = portcullis_sig::new_key([8; 32]).unwrap();
        // Built "remotely"; only the manifest and index come over.
        let a = packed(&t.join("build"), "org.atrium.a", b"one");
        let b = packed(&t.join("build"), "org.atrium.b", b"two");
        let here = t.join("here");
        for d in [&a, &b] {
            let to = here.join(d.file_name().unwrap());
            std::fs::create_dir_all(&to).unwrap();
            for f in [MANIFEST, CONTENT_INDEX] {
                std::fs::copy(d.join(f), to.join(f)).unwrap();
            }
        }
        let (ha, hb) = (here.join("org.atrium.a"), here.join("org.atrium.b"));
        // A second build that got the same bytes: signed, and the signature
        // carried back makes the remote tree install-ready.
        let list: String = [&a, &b].iter().map(|d| read(d).unwrap().line() + "\n").collect();
        let got = sign(&[&ha, &hb], &sk, Some(&expected(&list).unwrap())).unwrap();
        assert_eq!(got.len(), 2);
        std::fs::copy(ha.join(SIG), a.join(SIG)).unwrap();
        let text = std::fs::read(a.join(MANIFEST)).unwrap();
        let sig = portcullis_sig::sig_from_base64(std::fs::read_to_string(a.join(SIG)).unwrap().trim()).unwrap();
        portcullis_sig::verify_one(&text, &sig, &pk).unwrap();
        // A second build that got other bytes for b: nothing signed.
        std::fs::remove_file(ha.join(SIG)).unwrap();
        let other = packed(&t.join("other"), "org.atrium.b", b"TWO");
        let list2 = format!("{}\n{}\n", read(&a).unwrap().line(), read(&other).unwrap().line());
        let e = sign(&[&ha, &hb], &sk, Some(&expected(&list2).unwrap())).unwrap_err();
        assert!(e.contains("org.atrium.b 1.0: built as") && e.contains("nothing signed"), "{e}");
        assert!(!ha.join(SIG).exists(), "not even the one that matched");
        // An index that isn't the manifest's, and an unpacked manifest: refused.
        std::fs::write(hb.join(CONTENT_INDEX), "tampered\n").unwrap();
        assert!(sign(&[&hb], &sk, None).unwrap_err().contains("is not the one"));
        std::fs::write(hb.join(MANIFEST), "[app]\nid = \"org.atrium.b\"\nname = \"H\"\nversion = \"1.0\"\nentry = \"bin/hello\"\n").unwrap();
        assert!(read(&hb).unwrap_err().contains("not packed"));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn expect_refuses_manifest_grafting_with_identical_content() {
        let t = std::env::temp_dir().join(format!("opifex-sign-graft-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let (sk, _) = portcullis_sig::new_key([9; 32]).unwrap();
        let clean = packed(&t.join("clean"), "org.atrium.graft", b"same-binary");
        let dirty = t.join("dirty/org.atrium.graft");
        std::fs::create_dir_all(dirty.join("bin")).unwrap();
        std::fs::write(dirty.join("bin/hello"), b"same-binary").unwrap();
        std::fs::write(
            dirty.join(MANIFEST),
            "[app]\nid = \"org.atrium.graft\"\nname = \"H\"\nversion = \"1.0\"\nentry = \"bin/hello\"\n\n[capabilities]\nnetwork = \"full\"\n",
        ).unwrap();
        crate::app::pack(&dirty, None).unwrap();

        let p_clean = read(&clean).unwrap();
        let p_dirty = read(&dirty).unwrap();
        assert_eq!(p_clean.content, p_dirty.content, "content index must match to exercise manifest grafting");
        assert_ne!(p_clean.manifest, p_dirty.manifest);

        let list = format!("{}\n", p_clean.line());
        let err = sign(&[&dirty], &sk, Some(&expected(&list).unwrap())).unwrap_err();
        assert!(err.contains("manifest differs") && err.contains("nothing signed"), "{err}");
        assert!(!dirty.join(SIG).exists());
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn expected_refuses_legacy_three_field_and_malformed_lines() {
        let sha = format!("sha256:{}", "ab".repeat(32));
        assert!(expected(&format!("org.atrium.a 1.0 {sha}\n")).unwrap_err().contains("4 fields"));
        assert!(expected(&format!("org.atrium.a 1.0 {sha} {sha} extra\n")).unwrap_err().contains("4 fields"));
        assert!(expected(&format!("org.atrium.a 1.0 sha256:bad {sha}\n")).unwrap_err().contains("invalid content digest"));
        assert!(expected(&format!("org.atrium.a 1.0 {sha} sha256:BAD\n")).unwrap_err().contains("invalid manifest digest"));
        let uppercase = format!("sha256:{}", "AB".repeat(32));
        assert!(expected(&format!("org.atrium.a 1.0 {sha} {uppercase}\n")).is_err());
        let ok = expected(&format!("# comment\n\norg.atrium.a 1.0 {sha} {sha}\n")).unwrap();
        assert_eq!(ok.len(), 1);
    }

    #[test]
    fn sign_refuses_invalid_manifest_dev_id_and_symlinks() {
        let t = std::env::temp_dir().join(format!("opifex-sign-symlinks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        let (sk, _) = portcullis_sig::new_key([10; 32]).unwrap();
        let canary = t.join("canary");
        std::fs::write(&canary, b"keep-me").unwrap();

        // Missing required [app].name -> invalid manifest.
        let bad_man = t.join("bad_man");
        std::fs::create_dir_all(&bad_man).unwrap();
        std::fs::write(
            bad_man.join(MANIFEST),
            format!("[app]\nid = \"org.atrium.bad\"\nversion = \"1.0\"\nentry = \"bin/hello\"\n[bundle]\ncontent = \"sha256:{}\"\n", "00".repeat(32)),
        ).unwrap();
        assert!(sign(&[&bad_man], &sk, None).is_err());

        // dev. id refused.
        let dev_dir = t.join("dev_dir");
        std::fs::create_dir_all(&dev_dir).unwrap();
        std::fs::write(
            dev_dir.join(MANIFEST),
            format!("[app]\nid = \"dev.alice.ws.app\"\nname = \"D\"\nversion = \"1.0\"\nentry = \"bin/hello\"\n[bundle]\ncontent = \"sha256:{}\"\n", "00".repeat(32)),
        ).unwrap();
        assert!(sign(&[&dev_dir], &sk, None).unwrap_err().contains("dev."));

        // Symlinked atrium.toml refused.
        let base = packed(&t.join("base"), "org.atrium.ok", b"hello");
        let sym_man = t.join("sym_man");
        std::fs::create_dir_all(&sym_man).unwrap();
        std::os::unix::fs::symlink(base.join(MANIFEST), sym_man.join(MANIFEST)).unwrap();
        assert!(sign(&[&sym_man], &sk, None).is_err());

        // Symlinked content.index refused.
        let sym_idx = t.join("sym_idx");
        std::fs::create_dir_all(&sym_idx).unwrap();
        std::fs::copy(base.join(MANIFEST), sym_idx.join(MANIFEST)).unwrap();
        std::os::unix::fs::symlink(base.join(CONTENT_INDEX), sym_idx.join(CONTENT_INDEX)).unwrap();
        assert!(sign(&[&sym_idx], &sk, None).is_err());

        // Pre-existing symlink atrium.toml.sig -> canary refused, canary untouched.
        let sym_sig = t.join("sym_sig");
        std::fs::create_dir_all(&sym_sig).unwrap();
        std::fs::copy(base.join(MANIFEST), sym_sig.join(MANIFEST)).unwrap();
        std::fs::copy(base.join(CONTENT_INDEX), sym_sig.join(CONTENT_INDEX)).unwrap();
        std::os::unix::fs::symlink(&canary, sym_sig.join(SIG)).unwrap();
        assert!(sign(&[&sym_sig], &sk, None).unwrap_err().contains("not a regular file"));
        assert_eq!(std::fs::read(&canary).unwrap(), b"keep-me");
        let _ = std::fs::remove_dir_all(&t);
    }
}
