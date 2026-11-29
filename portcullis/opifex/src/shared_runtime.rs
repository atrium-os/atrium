//! Catalog selection and materialization of libraries explicitly delegated by an app.
use crate::catalogs::Cat;
use crate::content::{self, Entry, Kind};
use crate::daemon::{now, Daemon};
use crate::installed::Record;
use opifex_catalog::{
    self as oc,
    runtime::{Package, Runtime},
};
use portcullis_toml::schema::RuntimeRequirement;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const ARCHIVE_MAX: u64 = 128 << 20;
const LIB_MAX: u64 = 32 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub requirement: RuntimeRequirement,
    pub version: String,
    pub project: String,
    pub signer: String,
    pub recoveries: u64,
    pub arch: String,
    pub manifest_sha256: String,
    pub archive_sha256: String,
    pub content: String,
    /// SONAME and verified file digest, relative to the runtime cache root.
    pub libraries: Vec<(String, String)>,
}

pub(crate) struct Selection {
    receipt: Receipt,
    release: oc::Release,
    package: Runtime,
    third_party: bool,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn read(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io)?;
    let m = f.metadata().map_err(io)?;
    if !m.is_file() || m.len() > limit {
        return Err(format!("{}: invalid file or size", path.display()));
    }
    let mut bytes = Vec::new();
    f.take(limit + 1).read_to_end(&mut bytes).map_err(io)?;
    if bytes.len() as u64 > limit {
        return Err("runtime file exceeds limit".into());
    }
    Ok(bytes)
}

fn check_index(entries: &[Entry], package: &Runtime) -> Result<(), String> {
    if entries.len() != package.libraries.len()
        || entries.iter().any(|e| {
            e.kind != Kind::File || e.size > LIB_MAX || !package.libraries.contains(&e.path)
        })
        || entries.iter().map(|e| e.size).sum::<u64>() > ARCHIVE_MAX
    {
        return Err(
            "runtime index must contain exactly the declared library files within size limits"
                .into(),
        );
    }
    Ok(())
}

pub fn pack(tree: &Path, template: &str, key: Option<&str>) -> Result<Runtime, String> {
    let mut p: Package = toml::from_str(template).map_err(|e| format!("runtime template: {e}"))?;
    let entries = content::index_tree(tree)?;
    let index = content::index_text(&entries);
    p.runtime.content = content::digest_text(&index);
    let text = toml::to_string(&p).map_err(|e| e.to_string())?;
    Package::parse(&text)?;
    check_index(&entries, &p.runtime)?;
    for e in &entries {
        let file = tree.join(&e.path);
        crate::runtime::check_library(&read(&file, LIB_MAX)?, &file, &p.runtime.arch)?;
    }
    crate::driver::write_signed(tree, &index, &text, key)?;
    Ok(p.runtime)
}

pub(crate) fn select(
    requirements: &[RuntimeRequirement],
    uid: u32,
    cats: &[Cat],
    old: &[Receipt],
) -> Result<Vec<Selection>, String> {
    let arch = portcullis_toml::layer::host_arch();
    let mut plan = Vec::new();
    for req in requirements {
        let cat = cats
            .iter()
            .find(|c| {
                c.visible_to(uid)
                    && match &c.source {
                        Some(s) => req.catalog.strip_prefix("sha256:") == Some(&s.root_sha256),
                        None => req.catalog == "atrium",
                    }
            })
            .ok_or_else(|| format!("{}: runtime catalog unavailable", req.id))?;
        let root = cat.client.root()?;
        let head =
            oc::Head::parse(&fs::read_to_string(cat.client.dir.join(oc::HEAD)).map_err(io)?)?;
        if root.expires <= now() || head.expires <= now() {
            return Err(format!("{}: expired runtime catalog", req.id));
        }
        let local = cat.client.local()?;
        let mut selected: Option<Selection> = None;
        for r in local.releases.iter().filter(|r| {
            r.kind == "runtime"
                && r.id == req.id
                && r.arch == arch
                && (r.publisher == req.publisher
                    || r.publisher.is_empty() && req.publisher == "platform")
        }) {
            let digest = oc::hex(&Sha256::digest(&r.manifest));
            if req.pin.as_ref().is_some_and(|pin| pin != &digest)
                || local.is_revoked(&r.id, &r.version)
                || local.yanked.contains(&(r.id.clone(), r.version.clone()))
                || !cat.proven(&local, r)
            {
                continue;
            }
            let p = Package::parse(&r.manifest)?.runtime;
            if req.abi != p.abi
                || selected
                    .as_ref()
                    .is_some_and(|s| !oc::version_cmp(&r.version, &s.release.version).is_gt())
            {
                continue;
            }
            // Historical entries may have been signed before a publisher key rotation.
            if oc::check_release(
                r,
                &oc::Scope {
                    root: &root,
                    third_party: cat.third_party(),
                    publishers: &local.publishers,
                },
            )
            .is_err()
            {
                continue;
            }
            let recoveries = local
                .publishers
                .iter()
                .find(|p| p.id == r.publisher)
                .map_or(0, |p| p.recoveries);
            let receipt = Receipt {
                requirement: req.clone(),
                version: r.version.clone(),
                arch: arch.into(),
                signer: r.signer.clone(),
                recoveries,
                project: p.project.clone(),
                manifest_sha256: digest,
                archive_sha256: r.archive_sha256.clone(),
                content: p.content.clone(),
                libraries: Vec::new(),
            };
            selected = Some(Selection {
                receipt,
                release: r.clone(),
                package: p,
                third_party: cat.third_party(),
            });
        }
        let selected = selected
            .ok_or_else(|| format!("{}: no verified {} runtime for {arch}", req.id, req.abi))?;
        if let Some(prev) = old.iter().find(|p| &p.requirement == req) {
            let cmp = oc::version_cmp(&selected.receipt.version, &prev.version);
            if cmp.is_lt()
                || cmp.is_eq() && selected.receipt.manifest_sha256 != prev.manifest_sha256
            {
                return Err(format!(
                    "{}: refusing runtime downgrade or same-version replacement",
                    req.id
                ));
            }
        }
        if selected.release.archive_size > ARCHIVE_MAX {
            return Err("runtime archive exceeds size limit".into());
        }
        plan.push(selected);
    }
    Ok(plan)
}

pub(crate) fn approval(manifest: &str, plan: &[Selection]) -> String {
    let mut hash = Sha256::new();
    hash.update(manifest);
    for s in plan {
        hash.update(b"\0runtime\0");
        hash.update(&s.receipt.manifest_sha256);
        hash.update(&s.receipt.archive_sha256);
        hash.update(s.receipt.recoveries.to_le_bytes());
    }
    oc::hex(&hash.finalize())
}

pub(crate) fn changes(plan: &[Selection], old: &[Receipt]) -> (Vec<String>, bool) {
    let mut changes = Vec::new();
    let mut recovered = false;
    for s in plan {
        let r = &s.receipt;
        let prior = old.iter().find(|p| p.requirement == r.requirement);
        if prior
            .is_none_or(|p| p.manifest_sha256 != r.manifest_sha256 || p.recoveries != r.recoveries)
        {
            changes.push(format!(
                "{} {} (ABI {})",
                r.requirement.id, r.version, r.requirement.abi
            ));
        }
        recovered |= prior.is_some_and(|p| p.recoveries < r.recoveries);
    }
    (changes, recovered)
}

fn checked_index(dir: &Path, p: &Runtime) -> Result<(String, Vec<Entry>), String> {
    let idx = String::from_utf8(read(&dir.join(content::CONTENT_INDEX), 16 << 10)?)
        .map_err(|e| e.to_string())?;
    if content::digest_text(&idx) != p.content {
        return Err("runtime content index differs from signed manifest".into());
    }
    let entries = content::parse_index(&idx)?;
    check_index(&entries, p)?;
    Ok((idx, entries))
}

/// Only traverse real directories when composing two independently signed trees.
fn directories(tree: &Path) -> Result<(), String> {
    for sub in ["usr", "usr/lib", "lib", "libexec"] {
        match fs::symlink_metadata(tree.join(sub)) {
            Ok(m) if !m.is_dir() => {
                return Err(format!("runtime destination {sub} is not a directory"))
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
    }
    Ok(())
}

fn vacant(tree: &Path, name: &str) -> Result<(), String> {
    for dir in ["usr/lib", "lib"] {
        let p = tree.join(dir).join(name);
        match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
            Ok(_) => return Err(format!("runtime library collides with {}", p.display())),
        }
    }
    Ok(())
}

pub(crate) fn check_base(sysroot: &Path, rec: &Record) -> Result<(), String> {
    for r in &rec.runtimes {
        for (name, _) in &r.libraries {
            vacant(sysroot, name)?;
        }
    }
    Ok(())
}

impl Daemon {
    fn runtime_cache(&self) -> PathBuf {
        self.root.join("opifex/runtimes")
    }

    fn cache_runtime(&self, s: &Selection) -> Result<PathBuf, String> {
        let cache = self.runtime_cache();
        let dest = cache.join(&s.release.archive_sha256);
        if dest.try_exists().map_err(io)? {
            return Ok(dest);
        }
        fs::create_dir_all(&cache).map_err(io)?;
        let tmp = cache.join(".incoming");
        if tmp.try_exists().map_err(io)? {
            fs::remove_dir_all(&tmp).map_err(io)?;
        }
        fs::create_dir(&tmp).map_err(io)?;
        let result = (|| {
            let archive = tmp.join("bundle.insula");
            self.download_from(&s.release, &archive, s.third_party)?;
            let unpack = self.unpack(&archive, s.release.archive_size)?;
            let result = (|| {
                if read(
                    &unpack.join(content::MANIFEST),
                    s.release.manifest.len() as u64,
                )? != s.release.manifest.as_bytes()
                {
                    return Err("runtime archive manifest differs from signed catalog entry".into());
                }
                let (idx, entries) = checked_index(&unpack, &s.package)?;
                let prepared = tmp.join("files");
                fs::create_dir(&prepared).map_err(io)?;
                content::place(&unpack, &prepared, &entries)?;
                for e in &entries {
                    let file = prepared.join(&e.path);
                    crate::runtime::check_library(&read(&file, LIB_MAX)?, &file, &s.package.arch)?;
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).map_err(io)?;
                }
                fs::write(prepared.join(content::CONTENT_INDEX), idx).map_err(io)?;
                fs::rename(prepared, &dest).map_err(io)
            })();
            let _ = fs::remove_dir_all(unpack);
            result
        })();
        let _ = fs::remove_dir_all(tmp);
        result.map(|()| dest)
    }

    pub(crate) fn materialize(
        &self,
        tree: &Path,
        plan: Vec<Selection>,
    ) -> Result<Vec<Receipt>, String> {
        let mut receipts = Vec::new();
        if !plan.is_empty() {
            directories(tree)?;
            fs::create_dir_all(tree.join("usr/lib")).map_err(io)?;
        }
        for s in plan {
            let cache = self.cache_runtime(&s)?;
            let (_, entries) = checked_index(&cache, &s.package)?;
            let mut receipt = s.receipt;
            for e in entries {
                vacant(&self.sysroot, &e.path)?;
                vacant(tree, &e.path)?;
                let file = cache.join(&e.path);
                let (digest, len) = content::hash_file(&file)?;
                if digest != e.sha || len != e.size {
                    return Err("cached runtime differs from signed index".into());
                }
                fs::hard_link(file, tree.join("usr/lib").join(&e.path)).map_err(io)?;
                receipt.libraries.push((e.path, oc::hex(&digest)));
            }
            receipts.push(receipt);
        }
        Ok(receipts)
    }

    /// Every activated, retained, mounted or staged tree owns a filesystem link.
    pub(crate) fn collect_runtimes(&self) -> Result<(), String> {
        let cache = self.runtime_cache();
        if !cache.try_exists().map_err(io)? {
            return Ok(());
        }
        for entry in fs::read_dir(cache).map_err(io)? {
            let e = entry.map_err(io)?;
            if e.file_name().to_str() == Some(".incoming") {
                fs::remove_dir_all(e.path()).map_err(io)?;
                continue;
            }
            if !e
                .file_name()
                .to_str()
                .is_some_and(|s| oc::unhex32(s).is_some())
            {
                continue;
            }
            let mut referenced = false;
            for file in fs::read_dir(e.path()).map_err(io)? {
                if file.map_err(io)?.metadata().map_err(io)?.nlink() > 1 {
                    referenced = true;
                    break;
                }
            }
            if !referenced {
                fs::remove_dir_all(e.path()).map_err(io)?;
            }
        }
        Ok(())
    }
}

pub(crate) struct RuntimeUpdate {
    rec: Record,
    manifest: String,
    plan: Vec<Selection>,
    pub pending: crate::updates::Pending,
    recovered: bool,
}

impl RuntimeUpdate {
    fn token(&self) -> Result<String, String> {
        Ok(approval(&crate::revision::key(&self.rec)?, &self.plan))
    }
    pub(crate) fn describe(&self) -> Result<crate::proto::Described, String> {
        Ok(crate::proto::Described {
            id: self.rec.id.clone(),
            kind: "app".into(),
            name: self.pending.name.clone(),
            description: self.pending.why.clone(),
            latest: self.pending.to.clone(),
            installed: Some(self.rec.version.clone()),
            publisher: self.rec.publisher.clone(),
            catalog: self.rec.source.clone(),
            manifest_sha256: self.token()?,
            capabilities: crate::updates::caps(&self.manifest),
            added: self.pending.added.clone(),
            recovered: self.recovered,
            ..Default::default()
        })
    }

    pub(crate) fn apply(
        self,
        d: &Daemon,
        approved: Option<&str>,
    ) -> Result<crate::proto::Response, String> {
        if approved.is_some_and(|s| self.token().as_deref() != Ok(s))
            || self.recovered && approved.is_none()
        {
            return Err("shared runtime update requires current sheet approval".into());
        }
        let mut rec = self.rec;
        let m = portcullis_toml::Manifest::from_str(&self.manifest).map_err(|e| e.to_string())?;
        let tree = d.root.join("apps").join(&rec.id);
        let stage = crate::app::state(&d.root)
            .join("staging")
            .join(format!("{}.runtime", rec.id));
        if stage.try_exists().map_err(io)? {
            fs::remove_dir_all(&stage).map_err(io)?;
        }
        let prepare = (|| {
            crate::runtime::link_tree(&tree, &stage)?;
            directories(&stage)?;
            for r in &rec.runtimes {
                for (name, digest) in &r.libraries {
                    let path = stage.join("usr/lib").join(name);
                    if oc::hex(&content::hash_file(&path)?.0) != *digest {
                        return Err("installed runtime differs from receipt".into());
                    }
                    fs::remove_file(path).map_err(io)?;
                }
            }
            rec.runtimes = d.materialize(&stage, self.plan)?;
            let base = crate::runtime::resolve(&stage.join(m.entry()), &stage, &d.sysroot, false)?;
            rec.base = base.base;
            let local = base.local_files;
            rec.time = now();
            Ok(local)
        })();
        match prepare {
            Ok(local) => d.finish(&stage, &m, rec, local),
            Err(e) => {
                let _ = fs::remove_dir_all(stage);
                Err(e)
            }
        }
    }
}

impl Daemon {
    pub(crate) fn app_plan(
        &self,
        manifest: &str,
        uid: u32,
        old: Option<&Record>,
    ) -> Result<Vec<Selection>, String> {
        let m = portcullis_toml::Manifest::from_str(manifest).map_err(|e| e.to_string())?;
        if m.shared_runtimes.is_empty() {
            return Ok(Vec::new());
        }
        let report = portcullis_toml::validate(&m);
        if !report.errors.is_empty() {
            return Err(report.errors.join(", "));
        }
        select(
            &m.shared_runtimes,
            uid,
            &crate::catalogs::all(&self.state),
            old.map_or(&[], |r| &r.runtimes),
        )
    }

    pub(crate) fn runtime_update(
        &self,
        rec: &Record,
        uid: u32,
        cats: &[Cat],
    ) -> Result<Option<RuntimeUpdate>, String> {
        if rec.runtimes.is_empty() {
            return Ok(None);
        }
        if uid != 0 && uid != rec.installed_by {
            return Err("runtime update belongs to the person who installed this app".into());
        }
        let manifest =
            fs::read_to_string(self.root.join("apps").join(&rec.id).join(content::MANIFEST))
                .map_err(io)?;
        if oc::hex(&Sha256::digest(&manifest)) != rec.manifest_sha256 {
            return Err("installed manifest differs from receipt".into());
        }
        let m = portcullis_toml::Manifest::from_str(&manifest).map_err(|e| e.to_string())?;
        let plan = select(&m.shared_runtimes, rec.installed_by, cats, &rec.runtimes)?;
        let (changes, recovered) = changes(&plan, &rec.runtimes);
        if changes.is_empty() {
            return Ok(None);
        }
        let prefs = self.prefs().load();
        let mut action = crate::updates::decide(
            &manifest,
            &manifest,
            true,
            prefs.care.get(&rec.id).map(String::as_str),
        )
        .0;
        if recovered {
            action = crate::updates::Action::Ask;
        }
        let pending = crate::updates::Pending {
            id: rec.id.clone(),
            name: m.app.name,
            from: rec.version.clone(),
            to: changes.join(", "),
            action,
            added: changes,
            why: if recovered {
                "Shared runtime publisher key recovered"
            } else {
                "Shared runtime update"
            }
            .into(),
        };
        Ok(Some(RuntimeUpdate {
            rec: rec.clone(),
            manifest,
            plan,
            pending,
            recovered,
        }))
    }

    pub(crate) fn runtime_only(&self, id: &str, uid: u32) -> Result<Option<RuntimeUpdate>, String> {
        let Some(rec) = self.store().get(id)? else {
            return Ok(None);
        };
        if rec.runtimes.is_empty() {
            return Ok(None);
        }
        if rec.source != "side-load" {
            if let Ok((_, local, r)) = self.find(id, uid) {
                if oc::version_cmp(&r.version, &rec.version).is_gt()
                    || local.is_revoked(id, &rec.version) && r.version != rec.version
                {
                    return Ok(None);
                }
            }
        }
        self.runtime_update(&rec, uid, &crate::catalogs::all(&self.state))
    }
}
