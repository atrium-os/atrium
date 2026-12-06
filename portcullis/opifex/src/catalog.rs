//! `opifex catalog …`: publish into a catalog folder and sync a machine's
//! copy from one (opifex.md §6, §10; build step C1). Fetching over the
//! network through Nuntius is C4; here the source is a folder.
//!
//! ```text
//! opifex catalog root-new <cat> --name <n> --root <key> --root <key> --root <key> [--threshold 2]
//!                            --catalog <key> [--platform <key>] [--boot <key>] [--years 5] [--next yes [--retire-at <entry>]]
//! opifex catalog root-sign <cat> --key <root key> [--pub <root.pub.pem>]
//! opifex catalog add <cat> <pkg-dir> --arch <a> --archive <file> --url <https://…> [--url …] [--source <provenance.toml>]
//! opifex catalog klp-add <cat> --id <id> --arch <aarch64|amd64> (--ko <patch.klp.ko> --sig <patch.sig> [--archive <out.insula>] | --archive <file.insula>) --url <https://…> [--url …]
//! opifex catalog yank <cat> <id> <version> --reason <text> --key <pem> [--pub <pem>]
//! ```
//!
//! A key is a PEM file or a token key file (`opifex token ref`): the catalog's
//! root keys live on hardware tokens (opifex.md §5.1, §10.3).
//!
//! ```text
//! opifex catalog head <cat> --key <catalog.pem> [--days 14]
//! opifex catalog sync <state> --from <cat> [--root <root.toml>]
//! opifex catalog list <state>
//! ```
//!
//! Running a catalog of your own (opifex.md §6.5; C7):
//!
//! ```text
//! opifex catalog init <cat> --name <name> --keys <key-dir> [--roots 3] [--threshold 2] [--years 5]
//! opifex catalog register <cat> --name <publisher> --domain <d> [--domain …] --key <pub.pem> --sign <key.pem>
//! opifex catalog publisher <cat> rotate|scope|recover --id <pub:…> --key <pub.pem> --sign <pem> [--sign …]
//!                                [--name <n>] [--domain <d> …]
//! opifex catalog publishers <cat>
//! opifex catalog publish <cat> --key <catalog.pem> [--days 14]   (the same as head)
//! ```

use std::path::Path;

use opifex_catalog as oc;
use sha2::{Digest, Sha256};

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn read(p: &str) -> Result<String, String> { std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}")) }

/// The public PEM a key file stands for: a public PEM as it is, a private PEM's
/// or a token key's (`opifex token ref`) worked out.
fn public_of(p: &str) -> Result<String, String> {
    let t = read(p)?;
    if t.contains("-----BEGIN PUBLIC KEY-----") {
        return Ok(t);
    }
    portcullis_sig::public_pem(&t).map_err(|e| format!("{p}: {e:?}"))
}

/// `--pub` if given, else the signing key's own public key.
fn pub_for(flags: &Flags, key: &str) -> Result<String, String> {
    match flags.get("pub").and_then(|v| v.last()) {
        Some(p) => read(p),
        None => public_of(key),
    }
}

pub fn cmd(args: &[String]) -> Result<(), String> {
    let mut pos: Vec<String> = Vec::new();
    let mut flags: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(f) = a.strip_prefix("--") {
            let v = it.next().ok_or_else(|| format!("--{f} needs a value"))?;
            flags.entry(f.to_string()).or_default().push(v.clone());
        } else {
            pos.push(a.clone());
        }
    }
    let one = |f: &str| flags.get(f).and_then(|v| v.last()).cloned().ok_or_else(|| format!("--{f} is needed"));
    let p: Vec<&str> = pos.iter().map(String::as_str).collect();
    match p.as_slice() {
        ["sign-advisory", input, output] | ["sign-advisories", input, output] => {
            portcullis_token::install();
            use opifex::advisory::{self, Notice, Snapshot};
            let text = read(input)?;
            let key = read(&one("key")?)?;
            let bytes = if p[0] == "sign-advisory" {
                let notice: Notice = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                serde_json::to_vec(&advisory::sign("notice", notice, &key)?)
            } else {
                let snapshot: Snapshot = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                serde_json::to_vec(&advisory::sign("feed", snapshot, &key)?)
            }.map_err(|e| e.to_string())?;
            std::fs::write(output, bytes).map_err(|e| e.to_string())
        }
        ["verify-root", cat] => {
            use std::io::Read;
            let metadata = |name: &str| -> Result<String, String> {
                let path = Path::new(cat).join(name);
                let file = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let mut text = String::new();
                let limit = opifex::fetch::CATALOG_FILE_MAX;
                file.take(limit + 1).read_to_string(&mut text).map_err(|e| format!("{name}: {e}"))?;
                if text.len() as u64 > limit { return Err(format!("{name}: exceeds catalog limit")); }
                Ok(text)
            };
            let text = metadata(oc::ROOT)?;
            if oc::hex(&Sha256::digest(text.as_bytes())) != one("sha256")? {
                return Err("root.toml differs from the independently approved SHA-256".into());
            }
            let root = oc::Root::parse(&text)?;
            if root.expires <= now() { return Err("root.toml has expired".into()); }
            let signers = root.count_signers(&text, &metadata(oc::ROOT_SIG)?);
            if signers < root.threshold { return Err(format!("root.toml: {signers} distinct signers, need {}", root.threshold)); }
            println!("opifex: verified {:?} root v{} with {signers} distinct signatures", root.name, root.version);
            Ok(())
        }
        ["root-sign", cat] => {
            portcullis_token::install();
            let text = read(&format!("{cat}/{}", oc::ROOT))?;
            oc::Root::parse(&text)?;
            let key = one("key")?;
            let line = oc::sign_root(&text, &read(&key)?, &pub_for(&flags, &key)?)?;
            let sigp = Path::new(cat).join(oc::ROOT_SIG);
            let mut s = std::fs::read_to_string(&sigp).unwrap_or_default();
            s.push_str(&line);
            std::fs::write(&sigp, s).map_err(|e| e.to_string())?;
            println!("opifex: {} signed by {}", oc::ROOT, line.split(' ').next().unwrap_or(""));
            Ok(())
        }
        ["add", cat, pkg] => {
            let archive = one("archive")?;
            let bytes = std::fs::read(&archive).map_err(|e| format!("{archive}: {e}"))?;
            let sha = oc::hex(&Sha256::digest(&bytes));
            let log = oc::Log::for_dir(Path::new(cat))?;
            let root = log.root()?;
            // The signer: whichever publishing key in root.toml, or publisher's
            // current key in the log, signed the manifest.
            let manifest = read(&format!("{pkg}/atrium.toml"))?;
            let sig = read(&format!("{pkg}/atrium.toml.sig"))?;
            let der = portcullis_sig::sig_from_base64(sig.trim()).map_err(|e| format!("atrium.toml.sig: {e:?}"))?;
            let signs = |pem: &str| portcullis_sig::verify_one(manifest.as_bytes(), &der, pem).is_ok();
            let publishers = log.replay()?.publishers;
            let (pem, publisher) = match root.with_role("platform").find(|k| signs(&k.pem)) {
                Some(k) => (k.pem.clone(), String::new()),
                None => publishers.iter().find(|p| signs(&p.key)).map(|p| (p.key.clone(), p.id.clone()))
                    .ok_or("atrium.toml is not signed by a publishing key in root.toml or a publisher's current key")?,
            };
            let source = match flags.get("source") {
                None => None,
                Some(vals) if vals.len() > 1 => {
                    return Err("catalog add: --source may be specified at most once".into());
                }
                Some(vals) => {
                    let src_path = vals
                        .first()
                        .ok_or_else(|| "catalog add: --source needs a file".to_string())?;
                    let raw = opifex::content::read_regular_nofollow(
                        Path::new(src_path),
                        oc::source::MAX_PROVENANCE_TOML_BYTES as u64,
                    )?;
                    let text = std::str::from_utf8(&raw)
                        .map_err(|_| format!("{src_path}: not valid UTF-8"))?;
                    let prov = oc::SourceProvenance::parse(text)
                        .map_err(|err| format!("{src_path}: {err}"))?;
                    Some(prov)
                }
            };
            let arch = one("arch")?;
            let urls = flags.get("url").cloned().unwrap_or_default();
            let mut e = match source {
                Some(prov) => oc::release_entry_with_source(
                    Path::new(pkg),
                    &arch,
                    &sha,
                    bytes.len() as u64,
                    urls,
                    &pem,
                    now(),
                    prov,
                )?,
                None => oc::release_entry(
                    Path::new(pkg),
                    &arch,
                    &sha,
                    bytes.len() as u64,
                    urls,
                    &pem,
                    now(),
                )?,
            };
            if let Some(rel) = e.release.as_mut() {
                rel.publisher = publisher;
                if let Some(idx_path) = flags.get("cas-index").and_then(|v| v.last()) {
                    use std::io::Read;
                    let idx_f = oc::cas::open_readonly_nofollow(Path::new(idx_path))?;
                    let mut idx_bytes = Vec::new();
                    idx_f
                        .take(oc::cas::MAX_CAS_INDEX_BYTES as u64 + 1)
                        .read_to_end(&mut idx_bytes)
                        .map_err(|err| format!("{idx_path}: {err}"))?;
                    if idx_bytes.len() > oc::cas::MAX_CAS_INDEX_BYTES {
                        return Err(format!("{idx_path}: exceeds MAX_CAS_INDEX_BYTES"));
                    }
                    let idx_text = std::str::from_utf8(&idx_bytes)
                        .map_err(|_| format!("{idx_path}: not valid UTF-8"))?;
                    let parsed = oc::cas::CasIndex::parse(idx_text)?;
                    let arc_sha_bytes = <[u8; 32]>::from(Sha256::digest(&bytes));
                    if parsed.target_size != bytes.len() as u64 || parsed.target_sha256 != arc_sha_bytes {
                        return Err(format!("{idx_path}: CAS index disagrees with {archive}"));
                    }
                    let cas_urls = flags.get("cas-url").cloned().unwrap_or_default();
                    if cas_urls.is_empty() || !cas_urls.iter().all(|u| opifex::fetch::plain_https(u)) {
                        return Err("catalog add: --cas-index requires valid https --cas-url".into());
                    }
                    rel.cas_index_sha256 = oc::hex(&Sha256::digest(&idx_bytes));
                    rel.cas_index_size = idx_bytes.len() as u64;
                    rel.cas_urls = cas_urls;
                } else if flags.contains_key("cas-url") {
                    return Err("catalog add: --cas-url requires --cas-index".into());
                }
            }
            let n = log.append(&[e])?;
            println!("opifex: added entry {} (archive sha256 {sha}); sign a new head to publish it", n - 1);
            Ok(())
        }
        ["klp-add", cat] => klp_add(Path::new(cat), &flags),
        ["os-add", cat] => os_add(Path::new(cat), &flags),
        ["yank", cat, id, version] => {
            portcullis_token::install();
            let key = one("key")?;
            let e = oc::yank_entry(id, version, &one("reason")?, &read(&key)?, &pub_for(&flags, &key)?, now())?;
            oc::Log::for_dir(Path::new(cat))?.append(&[e])?;
            println!("opifex: yanked {id} {version}; sign a new head to publish it");
            Ok(())
        }
        ["head", cat] | ["publish", cat] => {
            portcullis_token::install();
            let days = flags.get("days").and_then(|v| v.last()).map(|d| d.parse::<u64>()).transpose()
                .map_err(|_| "--days: a number")?.unwrap_or(14);
            let h = oc::Log::open(Path::new(cat)).sign_head(&read(&one("key")?)?, now(), days)?;
            println!("opifex: head {} entries, root {}, expires in {days} days", h.size, oc::hex(&h.root));
            Ok(())
        }
        ["sync", state] => {
            let from = one("from")?;
            let c = match flags.get("root").and_then(|v| v.last()) {
                Some(r) => oc::Client::init(Path::new(state), &read(r)?)?,
                None => oc::Client::open(Path::new(state)),
            };
            // A catalog with no platform key is checked as a third party's.
            let c = if c.root()?.with_role("platform").next().is_none() { oc::Client::third_party(&c.dir) } else { c };
            let src = std::path::PathBuf::from(&from);
            let fetch = move |p: &str| std::fs::read(src.join(p)).map_err(|e| format!("{p}: {e}"));
            let l = c.update(&fetch, now())?;
            println!("opifex: catalog {:?} checked: {} entries, {} releases, {} klp", l.name, l.size, l.releases.len(), l.klps.len());
            Ok(())
        }
        ["list", state] => {
            let l = oc::Client::open(Path::new(state)).local()?;
            for (id, rs) in oc::by_id(&l) {
                let mut v: Vec<String> = rs.iter().map(|r| format!("{} ({})", r.version, r.arch)).collect();
                v.dedup();
                println!("  {id:<32} {:<6} {}", rs[0].kind, v.join(", "));
            }
            for k in &l.klps {
                println!("  {:<32} {:<6} epoch {} ({}, {})", k.id, oc::boot::KLP_KIND, k.patch_epoch, k.arch, k.target_name);
            }
            for o in &l.os_releases {
                let cas_tag = if o.rootfs_cas_urls.is_empty() { "bundle" } else { "cas-delta" };
                println!("  {:<32} {:<6} {} ({}, {})", o.id, oc::boot::OS_KIND, o.release, o.arch, cas_tag);
            }
            Ok(())
        }
        ["root-new", cat] => {
            portcullis_token::install();
            root_new(Path::new(cat), &flags)
        }
        ["init", cat] => init(Path::new(cat), &one("name")?, Path::new(&one("keys")?),
                              num(&flags, "roots", 3)?, num(&flags, "threshold", 2)?, num(&flags, "years", 5)?),
        ["register", cat] => {
            portcullis_token::install();
            let key = public_of(&one("key")?)?;
            let id = oc::publisher::publisher_id(&key)?;
            let p = publisher_entry(&flags, &id, "register", &key, None)?;
            let log = oc::Log::for_dir(Path::new(cat))?;
            log.append(&[p.clone().entry(now())])?;
            println!("opifex: registered {} as {id}; sign a new head to publish it.", p.name);
            proofs(&p.id, &p.domains);
            Ok(())
        }
        ["publisher", cat, action] if ["rotate", "scope", "recover"].contains(action) => {
            portcullis_token::install();
            let log = oc::Log::for_dir(Path::new(cat))?;
            let id = one("id")?;
            let cur = log.replay()?.publishers.into_iter().find(|p| p.id == id).ok_or_else(|| format!("{id}: not registered"))?;
            let key = match flags.get("key").and_then(|v| v.last()) { Some(k) => public_of(k)?, None => cur.key.clone() };
            let p = publisher_entry(&flags, &id, action, &key, Some(&cur))?;
            log.append(&[p.clone().entry(now())])?;
            println!("opifex: {action} of {id} added; sign a new head to publish it.");
            if *action == "scope" {
                proofs(&p.id, &p.domains);
            }
            Ok(())
        }
        ["publishers", cat] => {
            for p in oc::Log::for_dir(Path::new(cat))?.replay()?.publishers {
                println!("{}  {}  domains {}  kinds {}  key {}{}", p.id, p.name, p.domains.join(","), p.kinds.join(","),
                         &p.key_id[..16], if p.recoveries > 0 { format!("  ({} recoveries)", p.recoveries) } else { String::new() });
            }
            Ok(())
        }
        _ => Err("catalog: root-new | root-sign | verify-root | add | klp-add | os-add | yank | head | publish | sync | list | init | register | publisher | publishers (see opifex help)".into()),
    }
}

fn read_bounded_nofollow(p: &Path, min: usize, max: u64, label: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let f = opifex::content::open_nofollow(p)?;
    let meta = f.metadata().map_err(|e| format!("{label}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{label}: not a regular file"));
    }
    if meta.len() < min as u64 || meta.len() > max {
        return Err(format!("{label}: size {} out of bounds ({min}..={max})", meta.len()));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(max + 1).read_to_end(&mut buf).map_err(|e| format!("{label}: {e}"))?;
    if buf.len() < min || buf.len() as u64 > max {
        return Err(format!("{label}: read {} bytes outside ({min}..={max})", buf.len()));
    }
    Ok(buf)
}

fn klp_add(cat: &Path, flags: &Flags) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let one = |f: &str| flags.get(f).and_then(|v| v.last()).cloned().ok_or_else(|| format!("--{f} is needed"));
    let id = one("id")?;
    let arch = one("arch")?;
    let urls = flags.get("url").cloned().ok_or("--url <https://...> is needed")?;

    let log = oc::Log::for_dir(cat)?;
    if log.third_party {
        return Err("klp-add: third-party catalogs cannot distribute klp".into());
    }
    let root = log.root()?;

    let tmp_dir = cat.join(format!(".klp-add-{}", oc::hex(&random_seed()?[..16])));
    std::fs::DirBuilder::new().mode(0o700).create(&tmp_dir)
        .map_err(|e| format!("{}: {e}", tmp_dir.display()))?;

    let res = (|| {
        let (ko_bytes, sig_bytes, archive_bytes, content_digest) =
            if let (Some(ko_p), Some(sig_p)) = (flags.get("ko").and_then(|v| v.last()), flags.get("sig").and_then(|v| v.last())) {
                let ko_bytes = read_bounded_nofollow(Path::new(ko_p), 1, oc::boot::MAX_KLP_ARCHIVE_BYTES, ".klp.ko")?;
                let sig_bytes = read_bounded_nofollow(Path::new(sig_p), 1, oc::boot::MAX_KLP_SIG_BYTES as u64, ".sig")?;
                let stage = tmp_dir.join("pkg");
                std::fs::create_dir(&stage).map_err(|e| e.to_string())?;
                std::fs::write(stage.join("patch.klp.ko"), &ko_bytes).map_err(|e| e.to_string())?;
                std::fs::set_permissions(stage.join("patch.klp.ko"), std::fs::Permissions::from_mode(0o444)).map_err(|e| e.to_string())?;
                std::fs::write(stage.join("patch.sig"), &sig_bytes).map_err(|e| e.to_string())?;
                std::fs::set_permissions(stage.join("patch.sig"), std::fs::Permissions::from_mode(0o444)).map_err(|e| e.to_string())?;
                let entries = opifex::content::index_tree(&stage)?;
                let idx_text = opifex::content::index_text(&entries);
                let content_digest = opifex::content::digest_text(&idx_text);
                std::fs::write(stage.join(opifex::content::CONTENT_INDEX), &idx_text).map_err(|e| e.to_string())?;
                let archive_bytes = opifex::archive::pack(&stage)?;
                if let Some(out_archive) = flags.get("archive").and_then(|v| v.last()) {
                    let out_p = Path::new(out_archive);
                    if let Some(parent) = out_p.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    std::fs::write(out_p, &archive_bytes).map_err(|e| format!("{out_archive}: {e}"))?;
                }
                (ko_bytes, sig_bytes, archive_bytes, content_digest)
            } else {
                let archive_path = one("archive")?;
                let archive_bytes = read_bounded_nofollow(Path::new(&archive_path), 1, oc::boot::MAX_KLP_PACKED_ARCHIVE_BYTES, "archive")?;
                let unpacked = tmp_dir.join("unpacked");
                std::fs::create_dir(&unpacked).map_err(|e| e.to_string())?;
                opifex::archive::unpack(&archive_bytes[..], archive_bytes.len() as u64, &unpacked)?;
                let idx_bytes = read_bounded_nofollow(&unpacked.join(opifex::content::CONTENT_INDEX), 1, 64 * 1024, "content.index")?;
                let idx_text = std::str::from_utf8(&idx_bytes).map_err(|_| "content.index: not UTF-8".to_string())?;
                let content_digest = opifex::content::digest_text(idx_text);
                let entries = opifex::content::parse_index(idx_text)?;
                let mut ko_name = None;
                let mut sig_name = None;
                for e in &entries {
                    if e.kind != opifex::content::Kind::File || e.path.contains('/') {
                        return Err(format!("klp archive: disallowed entry {}", e.path));
                    }
                    if e.path.ends_with(".klp.ko") && ko_name.is_none() {
                        ko_name = Some(e.path.clone());
                    } else if e.path.ends_with(".sig") && sig_name.is_none() {
                        sig_name = Some(e.path.clone());
                    } else {
                        return Err(format!("klp archive: unexpected entry {}", e.path));
                    }
                }
                let (Some(ko_name), Some(sig_name)) = (ko_name, sig_name) else {
                    return Err("klp archive must contain exactly one .klp.ko and one .sig".into());
                };
                let staged = tmp_dir.join("verified");
                std::fs::create_dir(&staged).map_err(|e| e.to_string())?;
                opifex::content::place(&unpacked, &staged, &entries)?;
                let ko_bytes = read_bounded_nofollow(&staged.join(&ko_name), 1, oc::boot::MAX_KLP_ARCHIVE_BYTES, ".klp.ko")?;
                let sig_bytes = read_bounded_nofollow(&staged.join(&sig_name), 1, oc::boot::MAX_KLP_SIG_BYTES as u64, ".sig")?;
                (ko_bytes, sig_bytes, archive_bytes, content_digest)
            };

        let meta = oc::boot::verify_klp_artifact(&ko_bytes, &sig_bytes, &root)?;
        let archive_sha = oc::hex(&Sha256::digest(&archive_bytes));
        let entry = oc::boot::KlpCatalogEntry::from_verified_artifact(
            id,
            arch,
            meta,
            &archive_sha,
            archive_bytes.len() as u64,
            content_digest,
            urls,
        )?;
        let n = log.append(&[oc::klp_entry(entry.clone(), now())?])?;
        println!(
            "opifex: added klp entry {} ({} epoch {} arch {} archive sha256 {archive_sha}); sign a new head to publish it",
            n - 1, entry.id, entry.patch_epoch, entry.arch
        );
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    res
}

fn os_add(cat: &Path, flags: &Flags) -> Result<(), String> {
    use std::io::Read;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;

    let one = |f: &str| flags.get(f).and_then(|v| v.last()).cloned().ok_or_else(|| format!("--{f} is needed"));
    let id = one("id")?;
    let arch = one("arch")?;
    let bundle_dir = PathBuf::from(one("bundle-dir")?);
    let manifest_p = PathBuf::from(one("manifest")?);
    let sig_p = PathBuf::from(one("sig")?);
    let bundle_archive_p = PathBuf::from(one("bundle-archive")?);
    let bundle_urls = flags.get("bundle-url").cloned().ok_or("--bundle-url <https://...> is needed")?;

    let log = oc::Log::for_dir(cat)?;
    if log.third_party {
        return Err("os-add: third-party catalogs cannot distribute os".into());
    }
    let root = log.root()?;

    let m_bytes = read_bounded_nofollow(&manifest_p, 1, oc::boot::MAX_BOOT_MANIFEST_BYTES as u64, "boot.manifest")?;
    let m_text = std::str::from_utf8(&m_bytes).map_err(|_| "boot.manifest: not UTF-8".to_string())?;
    let s_bytes = read_bounded_nofollow(&sig_p, 1, oc::boot::MAX_SIG_LINE_BYTES as u64, "boot.manifest.sig")?;
    let s_text = std::str::from_utf8(&s_bytes).map_err(|_| "boot.manifest.sig: not UTF-8".to_string())?;
    let signed = oc::boot::SignedBootManifest::parse_and_verify(m_text, s_text, &root)?;
    let key = root.key(&signed.signer).ok_or("os-add: signer not in root.toml")?;
    if key.roles.as_slice() != ["boot"] {
        return Err("os-add: boot.manifest signer must carry exclusively the 'boot' role".into());
    }

    let tmp_dir = cat.join(format!(".os-add-{}", oc::hex(&random_seed()?[..16])));
    std::fs::DirBuilder::new().mode(0o700).create(&tmp_dir)
        .map_err(|e| format!("{}: {e}", tmp_dir.display()))?;

    let res = (|| -> Result<(), String> {
        let stage = tmp_dir.join("pkg");
        std::fs::DirBuilder::new().mode(0o755).create(&stage).map_err(|e| e.to_string())?;

        let mut rootfs_manifest_bytes: Option<Vec<u8>> = None;
        for bf in &signed.manifest.files {
            let rel = bf.path.trim_start_matches('/');
            let src = bundle_dir.join(rel);
            let f = opifex::content::open_nofollow(&src)?;
            let meta = f.metadata().map_err(|e| format!("{}: {e}", bf.path))?;
            if !meta.file_type().is_file() {
                return Err(format!("{}: not a regular file", bf.path));
            }
            let bytes = read_bounded_nofollow(&src, 0, oc::boot::MAX_OS_BUNDLE_ARCHIVE_BYTES, &bf.path)?;
            let got: oc::Hash = Sha256::digest(&bytes).into();
            if got != bf.sha256 {
                return Err(format!("{}: sha256 disagrees with boot.manifest", bf.path));
            }
            if bf.path == "/boot/kernel/rootfs.manifest" {
                rootfs_manifest_bytes = Some(bytes.clone());
            }
            let dst = stage.join(rel);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            std::fs::write(&dst, &bytes).map_err(|e| e.to_string())?;
            let mode = meta.permissions().mode() & 0o555;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(if (mode & 0o100) != 0 { 0o555 } else { 0o444 }))
                .map_err(|e| e.to_string())?;
        }
        let entries = opifex::content::index_tree(&stage)?;
        let idx_text = opifex::content::index_text(&entries);
        std::fs::write(stage.join(opifex::content::CONTENT_INDEX), &idx_text).map_err(|e| e.to_string())?;
        let archive_bytes = opifex::archive::pack(&stage)?;
        if archive_bytes.len() as u64 > oc::boot::MAX_OS_BUNDLE_ARCHIVE_BYTES {
            return Err("os-add: packed bundle exceeds MAX_OS_BUNDLE_ARCHIVE_BYTES".into());
        }
        if let Some(p) = bundle_archive_p.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        oc::cas::write_blob_atomic_replace(&bundle_archive_p, &archive_bytes, 0o644)?;
        let arc_sha = oc::hex(&Sha256::digest(&archive_bytes));

        let (cas_idx_sha, cas_idx_size, cas_urls) = match flags.get("rootfs-cas-index").and_then(|v| v.last()) {
            Some(idx_path) => {
                let rm_bytes = rootfs_manifest_bytes.as_deref()
                    .ok_or("os-add: --rootfs-cas-index requires /boot/kernel/rootfs.manifest in boot.manifest")?;
                let rm = oc::boot::RootfsManifest::parse(rm_bytes)?;
                let f = oc::cas::open_readonly_nofollow(Path::new(idx_path))?;
                let mut idx_bytes = Vec::new();
                f.take(oc::cas::MAX_CAS_INDEX_BYTES as u64 + 1)
                    .read_to_end(&mut idx_bytes)
                    .map_err(|e| format!("{idx_path}: {e}"))?;
                if idx_bytes.len() > oc::cas::MAX_CAS_INDEX_BYTES {
                    return Err(format!("{idx_path}: exceeds MAX_CAS_INDEX_BYTES"));
                }
                let idx_txt = std::str::from_utf8(&idx_bytes).map_err(|_| format!("{idx_path}: not UTF-8"))?;
                let parsed = oc::cas::CasIndex::parse(idx_txt)?;
                if parsed.target_size != rm.size || parsed.target_sha256 != rm.sha256 {
                    return Err(format!("{idx_path}: CAS index disagrees with rootfs.manifest"));
                }
                let idx_sha: oc::Hash = Sha256::digest(&idx_bytes).into();
                if rm.cas_index_sha256 != Some(idx_sha) || rm.cas_index_size != Some(idx_bytes.len() as u64) {
                    return Err(format!("{idx_path}: sha256/size disagrees with rootfs.manifest"));
                }
                let urls = flags.get("rootfs-cas-url").cloned().ok_or("os-add: --rootfs-cas-index requires --rootfs-cas-url")?;
                (oc::hex(&idx_sha), idx_bytes.len() as u64, urls)
            }
            None if flags.contains_key("rootfs-cas-url") => {
                return Err("os-add: --rootfs-cas-url requires --rootfs-cas-index".into());
            }
            None => (String::new(), 0, Vec::new()),
        };

        let entry = oc::boot::OsCatalogEntry {
            kind: oc::boot::OS_KIND.into(),
            id: id.clone(),
            release: signed.manifest.release.clone(),
            arch: arch.clone(),
            boot_manifest_sig: signed.sig_line(),
            boot_manifest: signed.raw,
            bundle_archive_sha256: arc_sha,
            bundle_archive_size: archive_bytes.len() as u64,
            bundle_urls,
            rootfs_cas_index_sha256: cas_idx_sha,
            rootfs_cas_index_size: cas_idx_size,
            rootfs_cas_urls: cas_urls,
            publisher: String::new(),
        };
        entry.verify_with_root(&root)?;
        let n = log.append(&[oc::os_entry(entry, now())?])?;
        println!("opifex: added os entry {} ({}, {arch}); sign a new head to publish it", n - 1, signed.manifest.release);
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    res
}

type Flags = std::collections::HashMap<String, Vec<String>>;

fn num(flags: &Flags, f: &str, default: u64) -> Result<u64, String> {
    flags.get(f).and_then(|v| v.last()).map(|v| v.parse::<u64>().map_err(|_| format!("--{f}: a number"))).transpose()
        .map(|v| v.unwrap_or(default))
}

/// A publisher record from the flags, signed by every `--sign` key.
fn publisher_entry(flags: &Flags, id: &str, action: &str, key: &str, cur: Option<&oc::publisher::Publisher>)
                   -> Result<oc::publisher::PublisherEntry, String> {
    let name = flags.get("name").and_then(|v| v.last()).cloned().or(cur.map(|c| c.name.clone())).ok_or("--name is needed")?;
    let domains = flags.get("domain").cloned().or(cur.map(|c| c.domains.clone())).ok_or("--domain is needed")?;
    let kinds = flags.get("kind").cloned().or(cur.map(|c| c.kinds.clone())).unwrap_or_else(|| vec!["app".into()]);
    let mut p = oc::publisher::PublisherEntry {
        id: id.into(), action: action.into(), name, domains, kinds, devices: cur.is_some_and(|c| c.devices),
        key: key.into(), sigs: Vec::new() };
    let signers = flags.get("sign").ok_or("--sign <key.pem> is needed (the keys that sign this record)")?;
    for s in signers {
        let sk = read(s)?;
        let pk = public_of(s)?;
        p.sign_with(&sk, &pk)?;
    }
    Ok(p)
}

/// What the publisher puts on each domain, for machines to find.
fn proofs(id: &str, domains: &[String]) {
    println!("Each domain proves it once, for every machine to check (either is enough):");
    for d in domains {
        println!("  DNS:   {} TXT \"{}\"", oc::publisher::proof_txt_name(d), oc::publisher::proof_text(id).trim());
        println!("  HTTPS: {} containing: {}", oc::publisher::proof_url(d), oc::publisher::proof_text(id).trim());
    }
}

fn random_seed() -> Result<[u8; 32], String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(b)
}

fn write_key(dir: &Path, name: &str) -> Result<(String, String), String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::io::Write;
    let (sk, pk) = portcullis_sig::new_key(random_seed()?).map_err(|e| format!("{e:?}"))?;
    let p = dir.join(format!("{name}.pem"));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    f.write_all(sk.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{name}.pub.pem")), &pk).map_err(|e| e.to_string())?;
    Ok((sk, pk))
}

/// An unsigned root.toml from public keys (or token key files): the key
/// ceremony's first step, and a next root.toml (`--next`: version + 1, the
/// old signatures cleared) when keys change hands. Each root key holder then
/// runs `root-sign`; a next root needs the threshold of the old keys *and* of
/// its own.
#[derive(serde::Serialize)]
struct RetiredKey { key: Vec<oc::Key> }

fn root_new(cat: &Path, flags: &Flags) -> Result<(), String> {
    let next = flags.get("next").and_then(|v| v.last()).is_some_and(|v| v == "yes");
    let rp = cat.join(oc::ROOT);
    let version = if rp.exists() {
        if !next {
            return Err(format!("{}: has a root.toml already (--next yes for the one after it)", cat.display()));
        }
        oc::Root::parse(&read(&rp.display().to_string())?)?.version + 1
    } else {
        1
    };
    let name = flags.get("name").and_then(|v| v.last()).cloned().ok_or("--name is needed")?;
    let roots = flags.get("root").cloned().unwrap_or_default();
    let threshold = num(flags, "threshold", 2)?;
    let years = num(flags, "years", 5)?;
    let catalog = flags.get("catalog").and_then(|v| v.last()).cloned().ok_or("--catalog <key> is needed (the key that signs heads)")?;
    let mut text = format!("schema = \"{}\"\nname = {:?}\nversion = {version}\nexpires = {}\nthreshold = {threshold}\n",
                           oc::ROOT_SCHEMA, name, now() + years * 365 * 86400);
    for r in &roots {
        text += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n", public_of(r)?);
    }
    text += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n", public_of(&catalog)?);
    let kinds: Vec<String> = oc::KINDS.iter().map(|k| format!("{k:?}")).collect();
    let platform = flags.get("platform").and_then(|v| v.last()).map(|p| public_of(p)).transpose()?;
    if let Some(pem) = &platform {
        text += &format!("\n[[key]]\npem = \"\"\"{pem}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [{}]\ndevices = true\n",
                         kinds.join(", "));
    }
    let boots = flags.get("boot").cloned().unwrap_or_default();
    for b in &boots {
        text += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n", public_of(b)?);
    }
    // A platform key is never dropped: the one being replaced stays, retired
    // at the log's current size (or --retire-at, for a key that was stolen
    // earlier), so machines can still check what it signed before.
    let mut retired = Vec::new();
    if version > 1 {
        let old = oc::Root::parse(&read(&rp.display().to_string())?)?;
        let size = oc::Log::open(cat).entries()?.len() as u64;
        let at = match flags.get("retire-at").and_then(|v| v.last()) {
            Some(n) => n.parse::<u64>().map_err(|_| "--retire-at: a log entry index")?.min(size),
            None => size,
        };
        for k in old.with_role("platform") {
            let kept = platform.as_deref().map(oc::key_id).transpose()? == Some(oc::key_id(&k.pem)?);
            if kept {
                if k.until.is_some() {
                    return Err("--platform: that key is retired, and a retired key never comes back".into());
                }
                continue;
            }
            let mut k = k.clone();
            let until = k.until.map_or(at, |u| u.min(at));
            k.until = Some(until);
            retired.push((oc::key_id(&k.pem)?, until));
            text += &format!("\n{}", toml::to_string(&RetiredKey { key: vec![k] }).map_err(|e| e.to_string())?);
        }
    }
    oc::Root::parse(&text)?;
    std::fs::create_dir_all(cat).map_err(|e| format!("{}: {e}", cat.display()))?;
    std::fs::write(&rp, &text).map_err(|e| e.to_string())?;
    std::fs::write(cat.join(oc::ROOT_SIG), "").map_err(|e| e.to_string())?;
    println!("opifex: {} version {version} for {name:?}: {} root keys, any {threshold} sign.", rp.display(), roots.len());
    for (id, until) in &retired {
        println!("  platform key {} retired: what it signed from log entry {until} on is revoked.", &id[..16.min(id.len())]);
    }
    println!("  Next: each root key holder runs  opifex catalog root-sign {} --key <their key>", cat.display());
    Ok(())
}

/// A new catalog: root keys and a catalog key in `keys`, a root.toml signed
/// by `threshold` of the root keys in `cat`.
fn init(cat: &Path, name: &str, keys: &Path, roots: u64, threshold: u64, years: u64) -> Result<(), String> {
    if cat.join(oc::ROOT).exists() {
        return Err(format!("{}: has a root.toml already", cat.display()));
    }
    if name.eq_ignore_ascii_case("atrium") || name.trim().is_empty() {
        return Err("--name: your catalog's own name".into());
    }
    std::fs::create_dir_all(keys).map_err(|e| format!("{}: {e}", keys.display()))?;
    std::fs::create_dir_all(cat).map_err(|e| format!("{}: {e}", cat.display()))?;
    let rk: Vec<(String, String)> = (1..=roots).map(|i| write_key(keys, &format!("root{i}"))).collect::<Result<_, _>>()?;
    let (_, cpk) = write_key(keys, "catalog")?;
    let mut text = format!("schema = \"{}\"\nname = {:?}\nversion = 1\nexpires = {}\nthreshold = {threshold}\n",
                           oc::ROOT_SCHEMA, name, now() + years * 365 * 86400);
    for (_, pk) in &rk {
        text += &format!("\n[[key]]\npem = \"\"\"{pk}\"\"\"\nroles = [\"root\"]\n");
    }
    text += &format!("\n[[key]]\npem = \"\"\"{cpk}\"\"\"\nroles = [\"catalog\"]\n");
    oc::Root::parse(&text)?;
    let mut sigs = String::new();
    for (sk, pk) in rk.iter().take(threshold as usize) {
        sigs += &oc::sign_root(&text, sk, pk)?;
    }
    std::fs::write(cat.join(oc::ROOT), &text).map_err(|e| e.to_string())?;
    std::fs::write(cat.join(oc::ROOT_SIG), sigs).map_err(|e| e.to_string())?;
    oc::Log::third_party(cat).sign_head(&std::fs::read_to_string(keys.join("catalog.pem")).map_err(|e| e.to_string())?, now(), 14)?;
    println!("opifex: catalog {name:?} in {}; keys in {}.", cat.display(), keys.display());
    println!("  Move root1..root{roots}.pem somewhere offline now: any {threshold} of them replace keys and recover publishers.");
    println!("  catalog.pem signs heads (CI's CATALOG_KEY secret). Next: opifex catalog register.");
    Ok(())
}
