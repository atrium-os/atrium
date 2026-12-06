//! opifexd's work (opifex.md §6.6, §7; build step C2). The binary
//! (`src/bin/opifexd.rs`) only listens; everything it does is here, so the
//! tests run it without a socket.
//!
//! opifexd is the privileged part. It never parses an archive: `opifex-check`
//! does, sandboxed. It never touches the network (C4 adds `opifex-fetch`).
//! What it does itself is what has to be right: the signature, every file
//! against the signed index (hashed as it copies), the swap into
//! `apps/<id>`, and the installed record.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use opifex_catalog as oc;
use sha2::{Digest, Sha256};

use crate::app;
use crate::shared_runtime;
use crate::catalogs::{self, Cat};
use crate::fetch;
use crate::updates::{self, Action, KlpInstalledRecord, KlpStore, KlpUpdate, OsUpdate, Pending, PrefStore};
use crate::installed::{Record, Store};
use crate::proto::{Described, Request, Response};

pub const MAX_KLP_ELF_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_KLP_SIG_BYTES: usize = 4096;
pub const DEFAULT_LIVEUPD_BIN: &str = "/usr/local/bin/atrium-liveupd";
pub const DEFAULT_KLPCTL_BIN: &str = "/usr/local/bin/klpctl";

/// Host environment observed (or injected in tests) for `kind = "klp"` and `kind = "os"` matching.
pub trait KlpHost {
    fn arch(&self) -> &str;
    fn min_epoch(&self) -> Result<u64, String>;
    fn target_build_id(&self, target_name: &str) -> Result<Option<Vec<u8>>, String>;
    fn running_os_release(&self) -> Option<String> {
        read_bounded_file(Path::new("/etc/atrium-release"), 1, 128, "atrium-release")
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

/// Applies a verified `.klp.ko` + `.sig` pair to the live kernel (or test double).
pub trait KlpApplier {
    fn apply_klp(
        &self,
        ko_path: &Path,
        sig_path: &Path,
        entry: &oc::boot::KlpCatalogEntry,
    ) -> Result<(), String>;
}

pub struct SystemKlpHost;

impl KlpHost for SystemKlpHost {
    fn arch(&self) -> &str {
        portcullis_toml::layer::host_arch()
    }

    fn min_epoch(&self) -> Result<u64, String> {
        #[cfg(target_os = "freebsd")]
        {
            if let Ok(out) = Command::new("/sbin/sysctl").args(["-n", "kern.klp.min_epoch"]).output() {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return s.parse::<u64>().map_err(|e| format!("kern.klp.min_epoch: {e}"));
                    }
                }
            }
        }
        Ok(0)
    }

    fn target_build_id(&self, target_name: &str) -> Result<Option<Vec<u8>>, String> {
        if target_name.is_empty()
            || target_name.len() > oc::boot::MAX_KLP_TARGET_NAME_LEN
            || !target_name.as_bytes()[0].is_ascii_alphanumeric()
            || target_name.contains("..")
            || !target_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!("invalid klp target_name {target_name:?}"));
        }
        #[cfg(target_os = "freebsd")]
        {
            let bootfile = Command::new("/sbin/sysctl")
                .args(["-n", "kern.bootfile"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());

            let candidate_path: Option<PathBuf> = if target_name == "kernel" {
                bootfile.map(PathBuf::from)
            } else {
                let mut dirs: Vec<PathBuf> = Vec::new();
                if let Some(bf) = bootfile.as_deref() {
                    if let Some(p) = Path::new(bf).parent() {
                        dirs.push(p.to_path_buf());
                    }
                }
                if let Ok(out) = Command::new("/sbin/sysctl").args(["-n", "kern.module_path"]).output() {
                    if out.status.success() {
                        for d in String::from_utf8_lossy(&out.stdout).trim().split(';') {
                            if !d.is_empty() {
                                dirs.push(PathBuf::from(d));
                            }
                        }
                    }
                }
                dirs.into_iter()
                    .flat_map(|d| [d.join(target_name), d.join(format!("{target_name}.ko"))])
                    .find(|p| p.is_file())
            };

            let Some(path) = candidate_path else {
                return Ok(None);
            };
            let bytes = read_bounded_file(&path, 64, 128 * 1024 * 1024, "klp target")?;
            return extract_elf_build_id(&bytes).map(Some);
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = target_name;
            Ok(None)
        }
    }
}

pub struct SystemKlpApplier;

fn validate_staged_arg(p: &Path, label: &str) -> Result<String, String> {
    let meta = fs::symlink_metadata(p).map_err(|e| format!("{label} {}: {e}", p.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{label} {} is not a regular file", p.display()));
    }
    let s = p.to_str().ok_or_else(|| format!("{label} path is not UTF-8"))?;
    if s.is_empty() || s.starts_with('-') || s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("{label} path contains disallowed characters"));
    }
    Ok(s.to_string())
}

impl KlpApplier for SystemKlpApplier {
    fn apply_klp(
        &self,
        ko_path: &Path,
        sig_path: &Path,
        _entry: &oc::boot::KlpCatalogEntry,
    ) -> Result<(), String> {
        let ko = validate_staged_arg(ko_path, "klp payload")?;
        let sig = validate_staged_arg(sig_path, "klp signature")?;
        let (bin, subcmd): (&str, &str) = if Path::new(DEFAULT_LIVEUPD_BIN).is_file() {
            (DEFAULT_LIVEUPD_BIN, "apply-klp")
        } else if Path::new(DEFAULT_KLPCTL_BIN).is_file() {
            (DEFAULT_KLPCTL_BIN, "apply")
        } else {
            return Err(format!(
                "no KLP applier found ({DEFAULT_LIVEUPD_BIN} or {DEFAULT_KLPCTL_BIN})"
            ));
        };
        let out = Command::new(bin)
            .args([subcmd, &ko, &sig])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .output()
            .map_err(|e| format!("{bin}: {e}"))?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if msg.is_empty() {
                format!("{bin} {subcmd} failed with {}", out.status)
            } else {
                format!("{bin} {subcmd}: {msg}")
            });
        }
        Ok(())
    }
}

/// Validated arguments handed to [`OsStager::stage_os`] after `boot.manifest` verification.
pub struct OsStageArgs<'a> {
    pub bundle_dir: &'a Path,
    pub manifest: &'a Path,
    pub sig: &'a Path,
    pub root_toml: &'a Path,
    pub rootfs_image: Option<&'a Path>,
    pub rootfs_chunks_dir: Option<&'a Path>,
    pub rootfs_cas_index: Option<&'a Path>,
    pub rootfs_cas_store: Option<&'a Path>,
    pub rootfs_seed: Option<&'a Path>,
    pub slot_a_root: Option<&'a str>,
    pub slot_b_root: Option<&'a str>,
    pub reason: Option<&'a str>,
}

/// Stages a verified OS/kernel bundle into the inactive A/B slot (`atrium-liveupd stage-ab`).
pub trait OsStager {
    fn stage_os(&self, args: &OsStageArgs<'_>) -> Result<String, String>;
}

pub struct SystemOsStager;

fn validate_staged_dir_arg(p: &Path, label: &str) -> Result<String, String> {
    let meta = fs::symlink_metadata(p).map_err(|e| format!("{label} {}: {e}", p.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!("{label} {} is not a non-symlink directory", p.display()));
    }
    let s = p.to_str().ok_or_else(|| format!("{label} path is not UTF-8"))?;
    if s.is_empty() || s.starts_with('-') || s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("{label} path contains disallowed characters"));
    }
    Ok(s.to_string())
}

fn validate_dev_arg(s: &str, label: &str) -> Result<String, String> {
    if !s.starts_with("/dev/")
        || s.len() <= "/dev/".len()
        || s.len() > 128
        || s.ends_with('/')
        || s.contains("//")
        || s.split('/').any(|seg| seg == "." || seg == "..")
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        return Err(format!("{label} '{s}' is not a valid /dev/ path"));
    }
    Ok(s.to_string())
}

fn validate_seed_arg(p: &Path, label: &str) -> Result<String, String> {
    use std::os::unix::fs::FileTypeExt;
    let meta = fs::symlink_metadata(p).map_err(|e| format!("{label} {}: {e}", p.display()))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(format!("{label} {} cannot be a symlink", p.display()));
    }
    let s = p.to_str().ok_or_else(|| format!("{label} path is not UTF-8"))?;
    if s.starts_with("/dev/") {
        if !(ft.is_char_device() || ft.is_block_device()) {
            return Err(format!("{label} {} must be a block or character device", p.display()));
        }
        return validate_dev_arg(s, label);
    }
    if !ft.is_file() {
        return Err(format!("{label} {} must be a /dev/ device or regular file", p.display()));
    }
    if s.is_empty() || s.starts_with('-') || s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!("{label} path contains disallowed characters"));
    }
    Ok(s.to_string())
}

impl OsStager for SystemOsStager {
    fn stage_os(&self, args: &OsStageArgs<'_>) -> Result<String, String> {
        if !Path::new(DEFAULT_LIVEUPD_BIN).is_file() {
            return Err(format!("missing liveupd binary ({DEFAULT_LIVEUPD_BIN})"));
        }
        let bundle = validate_staged_dir_arg(args.bundle_dir, "os bundle_dir")?;
        let manifest = validate_staged_arg(args.manifest, "os boot.manifest")?;
        let sig = validate_staged_arg(args.sig, "os boot.manifest.sig")?;
        let root_toml = validate_staged_arg(args.root_toml, "os root.toml")?;

        let mut cmd_args: Vec<String> = vec![
            "stage-ab".into(),
            "--bundle-dir".into(),
            bundle,
            "--manifest".into(),
            manifest,
            "--sig".into(),
            sig,
            "--root-toml".into(),
            root_toml,
            "--tpm-tier".into(),
            if Path::new("/dev/tpm0").exists() { "T" } else { "N" }.into(),
        ];
        if let Some(img) = args.rootfs_image {
            cmd_args.push("--rootfs-image".into());
            cmd_args.push(validate_staged_arg(img, "os rootfs_image")?);
        }
        if let Some(cdir) = args.rootfs_chunks_dir {
            cmd_args.push("--rootfs-chunks-dir".into());
            cmd_args.push(validate_staged_dir_arg(cdir, "os rootfs_chunks_dir")?);
        }
        if let Some(cas_idx) = args.rootfs_cas_index {
            cmd_args.push("--rootfs-cas-index".into());
            cmd_args.push(validate_staged_arg(cas_idx, "os rootfs_cas_index")?);
        }
        if let Some(cas_store) = args.rootfs_cas_store {
            cmd_args.push("--rootfs-cas-store".into());
            cmd_args.push(validate_staged_dir_arg(cas_store, "os rootfs_cas_store")?);
        }
        if let Some(seed) = args.rootfs_seed {
            cmd_args.push("--rootfs-seed".into());
            cmd_args.push(validate_seed_arg(seed, "os rootfs_seed")?);
        }
        if let (Some(a), Some(b)) = (args.slot_a_root, args.slot_b_root) {
            cmd_args.push("--slot-a-root".into());
            cmd_args.push(validate_dev_arg(a, "slot_a_root")?);
            cmd_args.push("--slot-b-root".into());
            cmd_args.push(validate_dev_arg(b, "slot_b_root")?);
            if Path::new("/usr/local/bin/tessera-fsck").is_file() {
                cmd_args.push("--fsck-bin".into());
                cmd_args.push("/usr/local/bin/tessera-fsck".into());
            }
        }
        if let Some(reason) = args.reason {
            if !reason.is_empty() && !reason.bytes().any(|b| b < 0x20 || b == 0x7f) {
                cmd_args.push("--reason".into());
                cmd_args.push(reason.to_string());
            }
        }

        let out = Command::new(DEFAULT_LIVEUPD_BIN)
            .args(&cmd_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .output()
            .map_err(|e| format!("{DEFAULT_LIVEUPD_BIN}: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            return Err(if !stderr.is_empty() {
                format!("{DEFAULT_LIVEUPD_BIN} stage-ab: {stderr}")
            } else if !stdout.is_empty() {
                format!("{DEFAULT_LIVEUPD_BIN} stage-ab: {stdout}")
            } else {
                format!("{DEFAULT_LIVEUPD_BIN} stage-ab failed with {}", out.status)
            });
        }
        Ok(if stdout.is_empty() {
            "staged".into()
        } else {
            stdout
        })
    }
}

fn read_bounded_file(p: &Path, min: usize, max: usize, label: &str) -> Result<Vec<u8>, String> {
    let f = crate::content::open_nofollow(p)?;
    let meta = f.metadata().map_err(|e| format!("{label}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{label} {}: not a regular file", p.display()));
    }
    if meta.len() < min as u64 || meta.len() > max as u64 {
        return Err(format!(
            "{label} {}: size {} out of bounds ({min}..={max})",
            p.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take((max as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("{label}: {e}"))?;
    if buf.len() < min || buf.len() > max {
        return Err(format!(
            "{label} {}: read {} bytes outside ({min}..={max})",
            p.display(),
            buf.len()
        ));
    }
    Ok(buf)
}

fn parse_gnu_build_id_note(data: &[u8]) -> Option<Vec<u8>> {
    let mut off = 0usize;
    for _ in 0..1024 {
        if off.checked_add(12)? > data.len() {
            break;
        }
        let namesz = u32::from_le_bytes(data.get(off..off + 4)?.try_into().ok()?) as usize;
        let descsz = u32::from_le_bytes(data.get(off + 4..off + 8)?.try_into().ok()?) as usize;
        let ntype = u32::from_le_bytes(data.get(off + 8..off + 12)?.try_into().ok()?);
        off += 12;
        let name_aligned = namesz.checked_add(3)? & !3;
        let desc_aligned = descsz.checked_add(3)? & !3;
        let total = name_aligned.checked_add(desc_aligned)?;
        if off.checked_add(total)? > data.len() {
            return None;
        }
        let name = data.get(off..off + namesz)?;
        let desc = data.get(off + name_aligned..off + name_aligned + descsz)?;
        if ntype == 3 && name == b"GNU\0" && (descsz == 20 || descsz == 32) {
            return Some(desc.to_vec());
        }
        off += total;
    }
    None
}

/// Extract `NT_GNU_BUILD_ID` (20-byte SHA-1 or 32-byte SHA-256) from an ELF64 little-endian file.
pub fn extract_elf_build_id(b: &[u8]) -> Result<Vec<u8>, String> {
    if b.len() < 64 || b.get(0..4) != Some(b"\x7fELF") || b[4] != 2 || b[5] != 1 {
        return Err("ELF target is not ELF64 little-endian".into());
    }
    let rd_u16 = |off: usize| -> Option<u16> {
        Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
    };
    let rd_u32 = |off: usize| -> Option<u32> {
        Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
    };
    let rd_u64 = |off: usize| -> Option<u64> {
        Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
    };

    let phoff = usize::try_from(rd_u64(0x20).ok_or("ELF: bad e_phoff")?).map_err(|_| "ELF: e_phoff")?;
    let phentsize = usize::from(rd_u16(0x36).ok_or("ELF: bad e_phentsize")?);
    let phnum = usize::from(rd_u16(0x38).ok_or("ELF: bad e_phnum")?);
    if phnum > 0 && phentsize >= 56 && phnum <= 4096 {
        if let Some(table_sz) = phnum.checked_mul(phentsize) {
            if let Some(ph_end) = phoff.checked_add(table_sz) {
                if let Some(ph_bytes) = b.get(phoff..ph_end) {
                    for ph in ph_bytes.chunks_exact(phentsize) {
                        let p_type = u32::from_le_bytes(ph[0..4].try_into().unwrap());
                        if p_type == 4 {
                            // PT_NOTE
                            let p_off = usize::try_from(u64::from_le_bytes(ph[8..16].try_into().unwrap())).ok();
                            let p_sz = usize::try_from(u64::from_le_bytes(ph[32..40].try_into().unwrap())).ok();
                            if let (Some(off), Some(sz)) = (p_off, p_sz) {
                                if let Some(end) = off.checked_add(sz) {
                                    if let Some(sec) = b.get(off..end) {
                                        if let Some(id) = parse_gnu_build_id_note(sec) {
                                            return Ok(id);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let shoff = usize::try_from(rd_u64(0x28).ok_or("ELF: bad e_shoff")?).map_err(|_| "ELF: e_shoff")?;
    let shentsize = usize::from(rd_u16(0x3a).ok_or("ELF: bad e_shentsize")?);
    let shnum = usize::from(rd_u16(0x3c).ok_or("ELF: bad e_shnum")?);
    if shnum > 0 && shentsize >= 64 && shnum <= 8192 {
        let table_sz = shnum.checked_mul(shentsize).ok_or("ELF: section table overflow")?;
        let sh_end = shoff.checked_add(table_sz).ok_or("ELF: section table overflow")?;
        if let Some(sh_bytes) = b.get(shoff..sh_end) {
            for sh in sh_bytes.chunks_exact(shentsize) {
                let sh_type = u32::from_le_bytes(sh[4..8].try_into().unwrap());
                if sh_type == 7 {
                    // SHT_NOTE
                    let sh_off = usize::try_from(u64::from_le_bytes(sh[24..32].try_into().unwrap())).ok();
                    let sh_sz = usize::try_from(u64::from_le_bytes(sh[32..40].try_into().unwrap())).ok();
                    if let (Some(off), Some(sz)) = (sh_off, sh_sz) {
                        if let Some(end) = off.checked_add(sz) {
                            if let Some(sec) = b.get(off..end) {
                                if let Some(id) = parse_gnu_build_id_note(sec) {
                                    return Ok(id);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let _ = rd_u32;
    Err("ELF lacks valid 20/32-byte NT_GNU_BUILD_ID".into())
}

pub struct Daemon {
    /// The Atrium state root (`/var/lib/atrium`): `apps/`, `opifex/`.
    pub root: PathBuf,
    /// Opifex's own state (`/var/db/atrium/opifex`): `catalog/`, `dl/`,
    /// `unpack/`, `installed.toml`.
    pub state: PathBuf,
    /// The system's root.toml, pinned on first sync.
    pub root_toml: PathBuf,
    /// The worker binary, and whether it may sandbox (false on host tests).
    pub check_bin: PathBuf,
    pub sandbox: bool,
    pub worker_uid: u32,
    /// The install sheet's uid (`_opifexsheet`), which may send
    /// `InstallApproved`; None: nobody but root installs.
    pub sheet_uid: Option<u32>,
    pub trust: portcullis_trust::Trust,
    pub require_content: bool,
    /// How to start the fetcher (`fetch::FETCH_CMD`), and where the catalog
    /// is served until it names its own locations (`fetch::CATALOG_URL`).
    pub fetch_cmd: Vec<String>,
    pub catalog_url: String,
    /// The fetcher for everything outside the Atrium catalog: catalogs people
    /// added, their archives, domain proofs (`fetch::FETCH_ANY_CMD`, C7).
    pub fetch_any_cmd: Vec<String>,
    /// praecod's socket, for the notice about updates waiting on a person
    /// (opifexd posts as a system poster: `PRAECO_SYSTEM_POSTERS=0:Updates`).
    pub praeco: Option<PathBuf>,
    /// Installed font packages and their pin list
    /// (`/usr/share/fonts/atrium-extra`, font.rs).
    pub fonts: PathBuf,
    /// The system root drivers and firmware are installed under (`/`,
    /// driver.rs).
    pub system: PathBuf,
    /// Where side-loaded bundles' libraries are read from (`/`).
    pub sysroot: PathBuf,
    /// Portcullis's launch registry (`portcullis_peer::DEFAULT_REGISTRY`):
    /// a file handed over by an app is installed for that app's person.
    pub app_registry: PathBuf,
    /// One change at a time.
    pub lock: Mutex<()>,
}

/// The largest file the sheet installs from (§7.4).
const LOCAL_MAX: u64 = 4 << 30;
/// How long a previewed file waits for the person's press.
const HOLD_SECS: u64 = 15 * 60;

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Daemon {
    pub fn catalog(&self) -> oc::Client { oc::Client::open(&self.state.join("catalog")) }
    pub fn store(&self) -> Store { Store::new(&self.state.join("installed.toml")) }
    pub fn klp_store(&self) -> KlpStore { KlpStore::new(&self.state) }
    pub fn downloads(&self) -> PathBuf { self.state.join("dl") }
    pub fn cas_cache(&self) -> PathBuf { self.state.join("cas") }

    /// [`Daemon::handle`], for a request that may have come with a file
    /// (fdpass): only `PreviewLocal` takes one, and only it needs one.
    pub fn handle_with(&self, uid: u32, r: Request, file: Option<std::os::fd::OwnedFd>) -> Response {
        match (r, file) {
            (Request::PreviewLocal { for_uid }, Some(f)) if uid == 0 || Some(uid) == self.sheet_uid =>
                self.preview_local(f, for_uid).unwrap_or_else(|message| Response::Error { message }),
            (Request::PreviewLocal { .. }, Some(_)) => Response::Error { message: "only the install sheet previews a file".into() },
            (r, _) => self.handle(uid, r),
        }
    }

    pub fn handle(&self, uid: u32, r: Request) -> Response {
        self.handle_with_all(uid, r, &SystemKlpApplier, &SystemKlpHost, &SystemOsStager)
    }

    /// Dispatch a daemon request with injectable KLP applier and host environment (for tests).
    pub fn handle_with_klp(
        &self,
        uid: u32,
        r: Request,
        applier: &dyn KlpApplier,
        host: &dyn KlpHost,
    ) -> Response {
        self.handle_with_all(uid, r, applier, host, &SystemOsStager)
    }

    /// Dispatch a daemon request with injectable KLP and OS staging backends (for tests).
    pub fn handle_with_all(
        &self,
        uid: u32,
        r: Request,
        applier: &dyn KlpApplier,
        host: &dyn KlpHost,
        stager: &dyn OsStager,
    ) -> Response {
        let admin = uid == 0;
        let res = match r {
            Request::CheckAppUpdates => self.person_for(uid).and_then(|person| self.locked(|| self.check_app_updates(person))),
            Request::AppUpdates { after } => self.person_for(uid).and_then(|who| self.locked(|| self.app_health(who, &after))),
            Request::ComponentUsers { project, after } => self.locked(|| {
                let ids = self.visible_apps(uid)?.into_iter().filter(|r| r.id > after
                    && r.inventory.as_ref().is_some_and(|i| i.components.iter().any(|c| c.project == project)))
                    .take(16).map(|r| r.id).collect();
                Ok(Response::Found { ids })
            }),
            Request::Components { id, offset, revision } => self.locked(|| {
                let rec = self.visible_apps(uid)?.into_iter().find(|r| r.id == id).ok_or("no such installed app")?;
                crate::inventory::page(&rec, offset, &revision)
            }),
            Request::Installed => self.locked(|| self.visible_apps(uid).map(|apps| Response::Installed {
                apps: apps.into_iter().map(Record::list_entry).collect()
            })),
            Request::Describe { id, for_uid } => {
                let who = match for_uid { Some(u) if admin || Some(uid) == self.sheet_uid => u, _ => uid };
                self.locked(|| self.person_for(who).and_then(|person| self.describe(&id, person)).map(|app| Response::Described { app }))
            }
            Request::Search { text } => self.search(&text, uid).map(|ids| Response::Found { ids }),
            Request::Catalogs => Ok(Response::Catalogs {
                items: catalogs::all(&self.state).iter().filter(|c| c.visible_to(uid)).map(catalogs::listed).collect() }),
            Request::PreviewCatalog { url } => self.preview_catalog(&url),
            Request::AddCatalog { url, root_sha256, machine, for_uid } if admin || Some(uid) == self.sheet_uid => {
                if machine && !admin {
                    Err("a catalog for everyone is added by an administrator".into())
                } else {
                    self.locked(|| self.add_catalog(&url, &root_sha256, machine, if admin && machine { 0 } else { for_uid }))
                }
            }
            Request::RemoveCatalog { slug } => self.locked(|| {
                let cats = catalogs::all(&self.state);
                let c = cats.iter().find(|c| c.third_party() && c.slug == slug).ok_or_else(|| format!("{slug}: not followed"))?;
                let s = c.source.as_ref().unwrap();
                if !admin && (s.machine || s.added_by != uid) {
                    return Err("only an administrator, or the person who added it, may remove a catalog".into());
                }
                catalogs::remove(&self.state, &slug)?;
                Ok(Response::Ok)
            }),
            Request::Updates => self.locked(|| self.visible_apps(uid).and_then(|visible| {
                self.updates_for(&visible, &catalogs::all(&self.state), self.person_for(uid)?).and_then(|items| {
                    let (klp, _) = self.klp_updates_with(host)?;
                    let p = self.prefs().load();
                    Ok(Response::Updates {
                        items,
                        last_sync: p.last_sync,
                        last_error: if admin || p.last_error.is_empty() { p.last_error } else { "Catalog check failed".into() },
                        klp,
                    })
                })
            })),
            Request::KlpList => self.locked(|| self.klp_updates_with(host).map(|(items, min_epoch)| {
                Response::KlpListed { items, min_epoch }
            })),
            Request::OsList => self.locked(|| self.os_updates_with(host).map(|(updates, running_release)| {
                Response::OsUpdates { updates, running_release }
            })),
            Request::SetUpdates { id, care } => self.set_care(uid, &id, &care).map(|_| Response::Ok),
            Request::InstallApproved { id, manifest_sha256, for_uid } if admin || Some(uid) == self.sheet_uid =>
                self.locked(|| self.install_catalog(&id, Some(&manifest_sha256), self.person_for(for_uid)?)),
            Request::PreviewLocal { .. } => Err("a preview comes with the file itself".into()),
            Request::InstallLocalApproved { token, manifest_sha256, for_uid } if admin || Some(uid) == self.sheet_uid =>
                self.locked(|| self.install_held(&token, &manifest_sha256, for_uid)),
            _ if !admin => Err("only an administrator, or a person on the install sheet, may change what is installed".into()),
            Request::InstallApproved { .. } | Request::AddCatalog { .. } | Request::InstallLocalApproved { .. } =>
                unreachable!("matched above"),
            Request::Install { id } => self.locked(|| self.install_catalog(&id, None, uid)),
            Request::InstallLocal { path } => self.locked(|| self.install_local(Path::new(&path), uid, None)),
            Request::Uninstall { id } => self.locked(|| self.uninstall(&id)),
            Request::Rollback { id } => self.locked(|| self.rollback(&id, None)),
            Request::ConfirmRollback { id, current, target } => self.locked(|| self.rollback(&id, Some((&current, &target)))),
            Request::Sync { from } => self.locked(|| self.sync(Path::new(&from))),
            Request::Tick => self.tick_with_all(
                true,
                applier,
                host,
                stager,
                std::env::var("OPIFEX_AUTO_STAGE_OS").ok().as_deref() == Some("1"),
            ),
            Request::RefreshBase => self.locked(|| self.refresh_base()),
            Request::KlpApply { id } => self.locked(|| self.apply_klp_with(id.as_deref(), applier, host)),
            Request::OsApply { release, slot_a_root, slot_b_root } => self.locked(|| {
                self.apply_os_with(
                    release.as_deref(),
                    slot_a_root.as_deref(),
                    slot_b_root.as_deref(),
                    host,
                    stager,
                )
            }),
            Request::StageOs {
                bundle_dir,
                manifest,
                sig,
                rootfs_image,
                rootfs_chunks_dir,
                rootfs_cas_index,
                rootfs_cas_store,
                rootfs_cas_url,
                rootfs_seed,
                slot_a_root,
                slot_b_root,
                reason,
            } => self.locked(|| {
                self.stage_os_with(
                    Path::new(&bundle_dir),
                    Path::new(&manifest),
                    Path::new(&sig),
                    rootfs_image.as_deref().map(Path::new),
                    rootfs_chunks_dir.as_deref().map(Path::new),
                    rootfs_cas_index.as_deref().map(Path::new),
                    rootfs_cas_store.as_deref().map(Path::new),
                    rootfs_cas_url.as_deref(),
                    rootfs_seed.as_deref().map(Path::new),
                    slot_a_root.as_deref(),
                    slot_b_root.as_deref(),
                    reason.as_deref(),
                    stager,
                )
            }),
        };
        res.unwrap_or_else(|message| Response::Error { message })
    }

    fn locked(&self, f: impl FnOnce() -> Result<Response, String>) -> Result<Response, String> {
        let _g = self.lock.lock().map_err(|_| "opifexd: lock poisoned".to_string())?;
        crate::revision::recover(&self.root, &self.state)?;
        f()
    }

    // ── questions ───────────────────────────────────────────────────────────

    /// The catalog `id` comes from for `uid`, and its newest release there:
    /// the one it was installed from, if installed (an id is never replaced
    /// from another catalog); else the Atrium catalog, then the others this
    /// person sees, in order. Third-party releases only once this machine
    /// checked their publisher's domain.
    pub fn find(&self, id: &str, uid: u32) -> Result<(Cat, oc::Local, oc::Release), String> {
        let arch = portcullis_toml::layer::host_arch();
        let rec = self.store().get(id)?;
        if uid != 0 && rec.is_some() && !self.visible_apps(uid)?.iter().any(|r| r.id == id) {
            return Err(format!("{id}: not in the catalog"));
        }
        let mut cats = catalogs::all(&self.state);
        if let Some(rec) = rec.filter(|r| r.source.starts_with("catalog:")) {
            let i = cats.iter().position(|c| c.client.local().is_ok_and(|l| c.tag(&l) == rec.source))
                .ok_or_else(|| format!("{id}: the catalog it came from ({}) is no longer followed", rec.source))?;
            let c = cats.swap_remove(i);
            if !c.visible_to(uid) { return Err(format!("{id}: no catalog visible to this person")); }
            let local = c.client.local()?;
            let r = c.offer(&local, id, arch).ok_or_else(|| format!("{id}: not in {} any more", rec.source))?;
            return Ok((c, local, r));
        }
        for c in cats.into_iter().filter(|c| c.visible_to(uid)) {
            let local = c.client.local()?;
            if let Some(r) = c.offer(&local, id, arch) {
                return Ok((c, local, r));
            }
        }
        Err(format!("{id}: not in the catalog"))
    }

    pub fn describe(&self, id: &str, uid: u32) -> Result<Described, String> {
        if let Some(update) = self.runtime_only(id, uid)? { return update.describe(); }
        let (cat, local, r) = self.find(id, uid)?;
        let r = &r;
        let pubrec = local.publishers.iter().find(|p| !r.publisher.is_empty() && p.id == r.publisher);
        let v: toml::Value = r.manifest.parse().map_err(|e| format!("{id}: {e}"))?;
        let app = ["app", "font", "driver", "firmware", "layer"].iter().find_map(|k| v.get(*k));
        let s = |k: &str| app.and_then(|a| a.get(k)).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let plain = |c: String| c.split('=').next().unwrap_or("").to_string();
        let capabilities: Vec<String> = updates::caps(&r.manifest).into_iter().map(plain).collect();
        let rec = self.store().get(id)?;
        let added = match &rec {
            Some(_) => {
                let have = fs::read_to_string(self.root.join("apps").join(id).join("atrium.toml")).unwrap_or_default();
                updates::decide(&have, &r.manifest, true, None).1.into_iter().map(plain).collect()
            }
            None => Vec::new(),
        };
        let (_,plan) = if r.kind == "app" { self.app_plan(&r.manifest,uid,rec.as_ref())? } else { (uid,Vec::new()) };
        let runtime_recovery = shared_runtime::changes(&plan,rec.as_ref().map_or(&[],|r| &r.runtimes)).1;
        let recovered = runtime_recovery || match (&rec, pubrec) { (Some(x), Some(p)) => p.recoveries > x.recoveries, _ => false };
        Ok(Described {
            id: id.into(), kind: r.kind.clone(), name: s("name"), description: s("description"),
            latest: r.version.clone(),
            publisher: if r.publisher.is_empty() { r.signer.clone() } else { r.publisher.clone() },
            catalog: local.name.clone(),
            capabilities, archive_size: r.archive_size.saturating_add(shared_runtime::archive_bytes(&plan)),
            runtime_only: false,
            runtime_updates: if rec.as_ref().is_some_and(|old| old.version == r.version && shared_runtime::changes(&plan,&old.runtimes).0.is_empty()) {
                Vec::new()
            } else { shared_runtime::summary(&plan) },
            installed: rec.as_ref().map(|x| x.version.clone()),
            manifest_sha256: shared_runtime::app_approval(&r.manifest,&plan,rec.as_ref())?, added,
            publisher_name: pubrec.map(|p| p.name.clone()).unwrap_or_default(),
            publisher_domains: pubrec.map(|p| p.domains.clone()).unwrap_or_default(),
            third_party: cat.third_party(), recovered, local: false,
            source_summary: r.source.as_ref().and_then(crate::proto::format_source_provenance),
        })
    }

    pub(crate) fn visible_apps(&self, uid: u32) -> Result<Vec<Record>, String> {
        let person = self.person_for(uid)?;
        let mut apps = self.store().load()?.apps;
        if person != 0 {
            let cats = catalogs::all(&self.state);
            let mut public = std::collections::BTreeSet::new();
            for c in cats.iter().filter(|c| c.visible_to(person)) {
                public.insert(c.tag(&c.client.local()?));
            }
            apps.retain(|r| r.installed_by == person || public.contains(&r.source)
                || (r.source == "side-load" && r.installed_by == 0));
        }
        Ok(apps)
    }

    pub fn search(&self, text: &str, uid: u32) -> Result<Vec<String>, String> {
        let t = text.to_lowercase();
        let mut ids = Vec::new();
        for c in catalogs::all(&self.state).iter().filter(|c| c.visible_to(uid)) {
            let local = c.client.local()?;
            ids.extend(oc::by_id(&local).into_iter()
                .filter(|(id, rs)| (id.to_lowercase().contains(&t) || rs.iter().any(|r| r.manifest.to_lowercase().contains(&t)))
                        && rs.iter().any(|r| r.kind != "runtime" && c.proven(&local, r)))
                .map(|(id, _)| id));
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    // ── changes ─────────────────────────────────────────────────────────────

    /// Page-open checks use pinned sources visible to this person. Coalesce
    /// opens, including failed attempts, separately for each catalog.
    fn check_app_updates(&self, person: u32) -> Result<Response, String> {
        for cat in catalogs::all(&self.state).into_iter().filter(|c| c.visible_to(person)) {
            let last = crate::advisory::saved(&cat.client.dir)?.last_attempt;
            if last != 0 && now().saturating_sub(last) < 300 { continue; }
            if cat.third_party() {
                if let Err(e) = self.sync_third(&cat) {
                    crate::advisory::refresh(&cat, false, Err(e), now())?;
                }
            } else {
                let url = cat.client.local()?.locations.into_iter().next().unwrap_or_else(|| self.catalog_url.clone());
                if !fetch::plain_https(&url) { return Err("invalid pinned catalog URL".into()); }
                if let Err(e) = self.sync(Path::new(&url)) {
                    crate::advisory::refresh(&cat, false, Err(e), now())?;
                }
            }
        }
        Ok(Response::Ok)
    }

    fn sync(&self, from: &Path) -> Result<Response, String> {
        let c = self.catalog();
        let origin = c.dir.join("origin.sha256");
        if !c.dir.join(oc::ROOT).try_exists().map_err(|e| e.to_string())? {
            if origin.try_exists().map_err(|e| e.to_string())? {
                fs::remove_file(&origin).map_err(|e| e.to_string())?;
            }
            let text = fs::read_to_string(&self.root_toml).map_err(|e| format!("{}: {e}", self.root_toml.display()))?;
            oc::Client::init(&c.dir, &text)?;
            crate::revision::write(&origin, oc::hex(&Sha256::digest(text.as_bytes())).as_bytes())?;
        } else if !origin.try_exists().map_err(|e| e.to_string())? {
            // An established catalog can still sync using its authenticated pinned
            // root if its original bootstrap configuration is no longer available.
            if let Ok(configured) = fs::read(&self.root_toml) {
                if fs::read(c.dir.join(oc::ROOT)).map_err(|e| e.to_string())? == configured {
                    crate::revision::write(&origin, oc::hex(&Sha256::digest(configured)).as_bytes())?;
                }
            }
        }
        let from = from.to_string_lossy().to_string();
        let everything = from.is_empty();
        // The Atrium catalog first; a failure there is reported after the
        // others have had their turn.
        let atrium: Result<oc::Local, String> = (|| Ok(if from.is_empty() || from.starts_with("https://") {
            // Over the network: the given base, else where the catalog says it
            // lives, else the default.
            let base = if !from.is_empty() { from } else {
                c.local()?.locations.first().cloned().unwrap_or_else(|| self.catalog_url.clone())
            };
            let net = std::cell::RefCell::new(fetch::Fetcher::new(self.fetch_cmd.clone()));
            let get = |p: &str| net.borrow_mut().get(&fetch::join(&base, p), fetch::CATALOG_FILE_MAX);
            let local = c.update(&get, now())?;
            let cat = catalogs::atrium(&self.state);
            crate::advisory::refresh(&cat, true, net.borrow_mut().get(&fetch::join(&base, crate::advisory::FEED), crate::advisory::LIMIT), now())?;
            local
        } else {
            let src = PathBuf::from(from);
            let get = |p: &str| fs::read(src.join(p)).map_err(|e| format!("{p}: {e}"));
            let local = c.update(&get, now())?;
            let cat = catalogs::atrium(&self.state);
            let feed = fs::File::open(src.join(crate::advisory::FEED)).and_then(|f| {
                let mut b = Vec::new();
                f.take(crate::advisory::LIMIT + 1).read_to_end(&mut b)?;
                Ok(b)
            }).map_err(|e| e.to_string());
            crate::advisory::refresh(&cat, true, feed, now())?;
            local
        }))();
        if let Err(e) = &atrium {
            crate::advisory::refresh(&catalogs::atrium(&self.state), false, Err(e.clone()), now())?;
        }
        // What the catalog's drivers are for, for dispensatord's lookup.
        if let Ok(l) = &atrium {
            if let Err(e) = crate::driver::write_idx(&self.state, l, portcullis_toml::layer::host_arch()) {
                eprintln!("opifexd: {e}");
            }
        }
        // The catalogs people added, each on its own; one failing stops none.
        let mut others = Vec::new();
        if everything {
            for cat in catalogs::all(&self.state).into_iter().filter(Cat::third_party) {
                let line = match self.sync_third(&cat) {
                    Ok(s) => format!("{}: {s}", cat.slug),
                    Err(e) => {
                        crate::advisory::refresh(&cat, false, Err(e.clone()), now())?;
                        format!("{}: {e}", cat.slug)
                    }
                };
                eprintln!("opifexd: {line}");
                others.push(line);
            }
        }
        let l = atrium.map_err(|e| if others.is_empty() { e } else { format!("{e} (others: {})", others.join("; ")) })?;
        Ok(Response::Synced { entries: l.size, releases: l.releases.len(), others, klp_releases: l.klps.len() })
    }

    /// Sync one added catalog through the open fetcher, then check the
    /// domains of publishers this machine hasn't checked yet.
    fn sync_third(&self, cat: &Cat) -> Result<String, String> {
        let src = cat.source.as_ref().ok_or("not an added catalog")?;
        let base = cat.client.local()?.locations.first().cloned().unwrap_or_else(|| src.url.clone());
        let net = std::cell::RefCell::new(fetch::Fetcher::new(self.fetch_any_cmd.clone()));
        let get = |p: &str| net.borrow_mut().get(&fetch::join(&base, p), fetch::CATALOG_FILE_MAX);
        let l = cat.client.update(&get, now())?;
        let missing = catalogs::prove(cat, &l, &mut |n| net.borrow_mut().txt(n),
                                      &mut |u| net.borrow_mut().get(u, fetch::PROOF_MAX), now())?;
        let offered = l.releases.iter().filter(|r| cat.proven(&l, r)).count();
        let mut s = format!("{} entries, {offered} releases offered, {} publishers", l.size, l.publishers.len());
        if !missing.is_empty() {
            s += &format!("; not proven: {}", missing.join("; "));
        }
        crate::advisory::refresh(cat, true, net.borrow_mut().get(&fetch::join(&base, crate::advisory::FEED), crate::advisory::LIMIT), now())?;
        Ok(s)
    }

    fn preview_catalog(&self, url: &str) -> Result<Response, String> {
        catalogs::host_of(url)?;
        let mut net = fetch::Fetcher::new(self.fetch_any_cmd.clone());
        let text = String::from_utf8(net.get(&fetch::join(url, oc::ROOT), fetch::CATALOG_FILE_MAX)?)
            .map_err(|_| "root.toml: not UTF-8")?;
        let root = oc::Root::parse(&text)?;
        if root.name.eq_ignore_ascii_case(&self.catalog().root().map(|r| r.name).unwrap_or_else(|_| "Atrium".into())) {
            return Err(format!("{url}: calls itself {:?}, the name of the system's catalog", root.name));
        }
        Ok(Response::CatalogPreview { url: url.into(), name: root.name, root_sha256: oc::hex(&Sha256::digest(text.as_bytes())),
                                      warning: catalogs::WARNING.into() })
    }

    fn add_catalog(&self, url: &str, sha: &str, machine: bool, uid: u32) -> Result<Response, String> {
        let Response::CatalogPreview { root_sha256, name, .. } = self.preview_catalog(url)? else { unreachable!() };
        if root_sha256 != sha {
            return Err(format!("{url}: its root.toml changed since it was shown; look again"));
        }
        let mut net = fetch::Fetcher::new(self.fetch_any_cmd.clone());
        let text = String::from_utf8(net.get(&fetch::join(url, oc::ROOT), fetch::CATALOG_FILE_MAX)?).map_err(|_| "root.toml")?;
        if oc::hex(&Sha256::digest(text.as_bytes())) != sha {
            return Err(format!("{url}: its root.toml changed since it was shown; look again"));
        }
        let cat = catalogs::add(&self.state, url, &text, machine, uid, now())?;
        match self.sync_third(&cat) {
            Ok(summary) => Ok(Response::CatalogAdded { slug: cat.slug.clone(), name, summary }),
            Err(e) => {
                let _ = catalogs::remove(&self.state, &cat.slug);
                Err(format!("{url}: not added: {e}"))
            }
        }
    }

    /// Run the worker on an archive file: a fresh folder, owned by the
    /// worker's uid, filled by it.
    pub(crate) fn unpack(&self, archive: &Path, size: u64) -> Result<PathBuf, String> {
        let base = self.state.join("unpack");
        fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        // One folder per job, even within a second (a driver unpacks its
        // firmware while its own folder is still in use).
        static JOB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = JOB.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = base.join(format!("job-{}-{}-{n}", std::process::id(), now()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if self.sandbox {
            std::os::unix::fs::chown(&dir, Some(self.worker_uid), Some(self.worker_uid)).map_err(|e| e.to_string())?;
        }
        let f = fs::File::open(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
        let mut cmd = Command::new(&self.check_bin);
        cmd.arg("unpack").arg(size.to_string()).arg("--into").arg(&dir)
            .arg("--uid").arg(self.worker_uid.to_string())
            .stdin(Stdio::from(f)).stdout(Stdio::piped()).stderr(Stdio::piped()).env_clear();
        if !self.sandbox {
            cmd.arg("--no-sandbox");
        }
        let out = cmd.output().map_err(|e| format!("{}: {e}", self.check_bin.display()))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dir);
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(dir)
    }

    pub(crate) fn finish(&self, stage: &Path, manifest: &portcullis_toml::Manifest, mut rec: Record, local_files: Vec<String>) -> Result<Response, String> {
        if !rec.publisher.is_empty() {
            if let Some(digest) = portcullis_toml::layer::content_digest(&rec.content) {
                let entries = crate::content::read_index(stage, digest)?;
                rec.inventory = crate::inventory::verified(stage, &entries, manifest.entry())?;
                if let Some(i) = &mut rec.inventory {
                    i.components.retain(|c| !rec.base.iter().any(|(p,_)| p == &c.path));
                    i.incomplete.retain(|path| !rec.base.iter().any(|(p,_)| p == path));
                    i.incomplete.extend(local_files);
                }
            }
        }
        for runtime in &rec.runtimes {
            let inventory = rec.inventory.get_or_insert_with(|| crate::inventory::Inventory {
                components: Vec::new(), incomplete: vec!["App component inventory unavailable".into()]
            });
            for (name, sha) in &runtime.libraries {
                inventory.components.push(crate::inventory::Component { project: runtime.project.clone(),
                    revision: runtime.version.clone(), patch: String::new(), path: format!("usr/lib/{name}"), sha256: sha.clone() });
            }
        }
        if let Some(i) = &mut rec.inventory { i.incomplete.sort(); i.incomplete.dedup(); }
        crate::revision::activate(&self.root, &self.state, stage, &rec, manifest, &self.trust, true)?;
        let (id, version) = (rec.id.clone(), rec.version.clone());
        Ok(Response::Done { id, version })
    }

    /// Install the newest catalog release of `id` for `uid`. With `approved`,
    /// only if that release's manifest is the one the sheet showed.
    // ── updates (C5) ────────────────────────────────────────────────────────

    pub fn prefs(&self) -> PrefStore { PrefStore::new(&self.state) }

    fn praeco_post(&self, urgency: u8, title: &str, body: &str) {
        if let Some(sock) = &self.praeco {
            if let Err(e) = praeco::client::post(sock, urgency, title, body) {
                eprintln!("opifexd: praecod: {e}");
            }
        }
    }

    /// Whether `signer` publishes for the same publisher as `have`: from this
    /// catalog, and the same key or, in the Atrium catalog where the platform
    /// is the only publisher, a platform key of the current root (a rotated
    /// platform key is still Atrium).
    fn same_publisher(&self, have: &crate::installed::Record, r: &oc::Release, cat: &Cat, local: &oc::Local, root: &oc::Root) -> bool {
        if have.source != cat.tag(local) {
            return false;
        }
        // A publisher record: the same publisher id, whatever key signs now.
        if !r.publisher.is_empty() {
            return have.publisher == r.publisher;
        }
        let signer = r.signer.as_str();
        let platform = |k: &str| root.key(k).is_some_and(|k| k.roles.iter().any(|r| r == "platform"));
        have.publisher == signer || (platform(signer) && (platform(&have.publisher) || root.key(&have.publisher).is_none()))
    }

    /// Installed apps with a newer release, and what happens to each.
    pub fn updates(&self) -> Result<Vec<Pending>, String> {
        let cats = catalogs::all(&self.state);
        self.updates_for(&self.store().load()?.apps, &cats, 0)
    }

    pub(crate) fn catalog_updates_for(&self, apps: &[Record], cats: &[Cat], viewer: u32) -> Result<Vec<Pending>, String> {
        let prefs = self.prefs().load();
        let mut out = Vec::new();
        for rec in apps {
            if !rec.runtimes.is_empty() && viewer != 0 && viewer != rec.installed_by { continue; }
            // From the catalog it came from; a side-loaded app is compared
            // with the Atrium catalog only to say why it isn't updated.
            let cat = if rec.source == "side-load" { cats.first() } else { catalogs::of_source(&cats, &rec.source) };
            let Some(cat) = cat else { continue };
            if !cat.client.dir.join(oc::ROOT).is_file() {
                continue;
            }
            let (local, root) = (cat.client.local()?, cat.client.root()?);
            let Some(r) = cat.offer(&local, &rec.id, portcullis_toml::layer::host_arch()) else { continue };
            let r = &r;
            // An installed version its signer's key no longer vouches for
            // (root.toml `until`) is replaced by the newest one that still
            // counts, even an older one.
            let revoked = rec.source != "side-load" && local.is_revoked(&rec.id, &rec.version);
            let newer = oc::version_cmp(&r.version, &rec.version) == std::cmp::Ordering::Greater;
            if r.kind != rec.kind || !(newer || revoked && r.version != rec.version) {
                continue;
            }
            let same = self.same_publisher(&rec, r, cat, &local, &root);
            let recovered = local.publishers.iter().any(|p| p.id == r.publisher && p.recoveries > rec.recoveries);
            let care = prefs.care.get(&rec.id).map(String::as_str);
            let (action, added) = match rec.kind.as_str() {
                "app" => {
                    let have = fs::read_to_string(self.root.join("apps").join(&rec.id).join("atrium.toml")).unwrap_or_default();
                    let plan = self.app_plan(&r.manifest,if viewer == 0 { rec.installed_by } else { viewer },Some(rec));
                    match (plan, updates::decide(&have, &r.manifest, same, care)) {
                        (Err(e), _) => (Action::Refused,vec![e]),
                        (Ok((_,p)), (Action::Background | Action::Notify, a)) if shared_runtime::changes(&p,&rec.runtimes).1 => (Action::Ask,a),
                        // After a key recovery the person is asked again (§7.7).
                        (_, (Action::Background | Action::Notify, a)) if same && recovered => (Action::Ask, a),
                        (_, d) => d,
                    }
                }
                _ if !same => (Action::Refused, Vec::new()),
                // Fonts hold no power: like an app that asks for nothing.
                "font" if care != Some("notify") => (Action::Background, Vec::new()),
                // Layers, drivers, firmware: an administrator applies them.
                _ => (Action::Notify, Vec::new()),
            };
            let action = if revoked && action == Action::Background { Action::Notify } else { action };
            let why = match (action, rec.source.as_str()) {
                _ if revoked => "the installed version was signed by a revoked key".to_string(),
                (Action::Refused, _) if same && !added.is_empty() => added.join(", "),
                (Action::Refused, "side-load") => "side-loaded: update it by side-loading".to_string(),
                (Action::Refused, _) => "another publisher".to_string(),
                (Action::Ask, _) if recovered => "its publisher's key was replaced by a recovery".to_string(),
                _ => String::new(),
            };
            let name = updates::name(&r.manifest).unwrap_or_else(|| rec.id.clone());
            out.push(Pending { id: rec.id.clone(), name, from: rec.version.clone(), to: r.version.clone(), action, added, why });
        }
        Ok(out)
    }

    pub(crate) fn updates_for(&self, apps: &[Record], cats: &[Cat], viewer: u32) -> Result<Vec<Pending>, String> {
        let mut out = self.catalog_updates_for(apps,cats,viewer)?;
        for rec in apps.iter().filter(|r| !r.runtimes.is_empty() && (viewer == 0 || viewer == r.installed_by)) {
            let app = out.iter().find(|p| p.id == rec.id);
            match self.selected_runtime(rec,rec.installed_by,cats,app) {
                Ok(Some(update)) => { out.retain(|p| p.id != rec.id); out.push(update.pending); }
                Ok(None) => {}
                Err(why) => {
                    out.retain(|p| p.id != rec.id);
                    out.push(Pending { id:rec.id.clone(), name:rec.id.clone(), from:rec.version.clone(),
                        to:rec.version.clone(), action:Action::Refused, added:Vec::new(), why });
                }
            }
        }
        Ok(out)
    }

    /// Installed catalog packages whose version is revoked: "id version".
    pub fn revoked_installed(&self) -> Result<Vec<String>, String> {
        let cats = catalogs::all(&self.state);
        let mut out = Vec::new();
        for rec in self.store().load()?.apps {
            let Some(cat) = catalogs::of_source(&cats, &rec.source) else { continue };
            if cat.client.dir.join(oc::ROOT).is_file() && cat.client.local()?.is_revoked(&rec.id, &rec.version) {
                out.push(format!("{} {}", rec.id, rec.version));
            }
        }
        Ok(out)
    }

    // ── base-system files in app trees (§7.5) ───────────────────────────────

    /// After a base update (and at every start): give each installed app the
    /// base's current rtld and libraries, swapping its tree whole. Run by
    /// whatever installs the base, as `opifex refresh-base`.
    pub fn refresh_base(&self) -> Result<Response, String> {
        let (mut apps, mut failed) = (Vec::new(), Vec::new());
        for rec in self.store().load()?.apps.into_iter().filter(|r| r.kind == "app") {
            if crate::runtime::base_current(&rec.base, &self.sysroot) && shared_runtime::check_base(&self.sysroot,&rec).is_ok() {
                continue;
            }
            match self.rebase_one(&rec.id) {
                Ok(true) => apps.push(rec.id),
                Ok(false) => {}
                Err(e) => {
                    eprintln!("opifexd: {}: base files: {e}", rec.id);
                    failed.push(format!("{}: {e}", rec.id));
                }
            }
        }
        crate::revision::collect_unused(&self.root, &self.state)?; self.collect_runtimes()?;
        Ok(Response::Refreshed { apps, failed })
    }

    /// Refresh one app's base files; true when its tree was swapped.
    fn rebase_one(&self, id: &str) -> Result<bool, String> {
        let mut rec = self.store().get(id)?.ok_or_else(|| format!("{id}: not installed"))?;
        shared_runtime::check_base(&self.sysroot,&rec)?;
        let dest = self.root.join("apps").join(id);
        let text = fs::read_to_string(dest.join("atrium.toml")).map_err(|e| format!("{}: {e}", dest.display()))?;
        let m = portcullis_toml::Manifest::from_str(&text).map_err(|e| format!("{e:?}"))?;
        let staging = self.root.join("opifex/staging");
        fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
        let new = staging.join(format!("{id}.rebase.{}", std::process::id()));
        let _ = fs::remove_dir_all(&new);
        let r = match crate::runtime::rebase(&dest, &new, m.entry(), &self.sysroot, rec.source == "side-load" && rec.runtimes.is_empty()) {
            Ok(r) => r,
            Err(e) => { let _ = fs::remove_dir_all(&new); return Err(e); }
        };
        if rec.arch.is_empty() { rec.arch = portcullis_toml::layer::host_arch().into(); }
        if rec.manifest_sha256.is_empty() { rec.manifest_sha256 = oc::hex(&Sha256::digest(text.as_bytes())); }
        let swapped = r.copied > 0 || r.base != rec.base;
        rec.base = r.base;
        if swapped {
            crate::revision::activate(&self.root, &self.state, &new, &rec, &m, &self.trust, false)?;
        } else {
            let _ = fs::remove_dir_all(&new);
        }
        Ok(swapped)
    }

    fn set_care(&self, uid: u32, id: &str, care: &str) -> Result<(), String> {
        let rec = self.store().get(id)?.ok_or_else(|| format!("{id}: not installed"))?;
        if uid != 0 && uid != rec.installed_by {
            return Err("only an administrator or the person who installed it may change how it updates".into());
        }
        let ps = self.prefs();
        let mut p = ps.load();
        match care {
            "notify" => { p.care.insert(id.into(), "notify".into()); }
            "auto" => { p.care.remove(id); }
            _ => return Err("care: \"notify\" or \"auto\"".into()),
        }
        ps.save(&p)
    }

    /// The daily round: sync (over the network when `net`), install what may
    /// go in the background (each for the person who installed it), announce
    /// what waits on a person, once per version.
    pub fn tick(&self, net: bool) -> Result<Response, String> {
        self.tick_with_klp(net, &SystemKlpApplier, &SystemKlpHost)
    }

    pub fn tick_with_klp(&self, net: bool, applier: &dyn KlpApplier, host: &dyn KlpHost) -> Result<Response, String> {
        let auto_stage_os = std::env::var("OPIFEX_AUTO_STAGE_OS").ok().as_deref() == Some("1");
        self.tick_with_all(net, applier, host, &SystemOsStager, auto_stage_os)
    }

    pub fn tick_with_all(
        &self,
        net: bool,
        applier: &dyn KlpApplier,
        host: &dyn KlpHost,
        stager: &dyn OsStager,
        auto_stage_os: bool,
    ) -> Result<Response, String> {
        self.locked(|| { crate::revision::collect_unused(&self.root, &self.state)?; self.collect_runtimes()?; Ok(Response::Ok) })?;
        let ps = self.prefs();
        if net {
            let r = self.locked(|| self.sync(Path::new("")));
            let mut p = ps.load();
            p.last_sync = now();
            p.last_error = match &r { Err(e) => e.clone(), Ok(_) => String::new() };
            ps.save(&p)?;
            r?;
        }
        let mut installed = Vec::new();
        let mut waiting = Vec::new();
        for u in self.updates()? {
            match u.action {
                Action::Background => {
                    let by = self.store().get(&u.id)?.map(|r| r.installed_by).unwrap_or(0);
                    match self.locked(|| {
                        let rec = self.store().get(&u.id)?.ok_or("app no longer installed")?;
                        let pending = self.updates_for(std::slice::from_ref(&rec),&catalogs::all(&self.state), by)?;
                        if rec.installed_by != by || !pending.iter().any(|p| p.id == u.id && p.to == u.to && p.action == Action::Background) {
                            return Err("update or consent changed".into());
                        }
                        self.install_catalog(&u.id, None, by)
                    }) {
                        Ok(_) => installed.push(format!("{} {}", u.id, u.to)),
                        Err(e) => eprintln!("opifexd: update {} {}: {e}", u.id, u.to),
                    }
                }
                Action::Notify | Action::Ask => waiting.push(u),
                Action::Refused => eprintln!("opifexd: update {} {} refused: {}", u.id, u.to, u.why),
            }
        }
        let (klp_applied, klp_err) = {
            let _g = self.lock.lock().map_err(|_| "opifexd: lock poisoned".to_string())?;
            crate::revision::recover(&self.root, &self.state)?;
            if !catalogs::atrium(&self.state).client.dir.join(oc::ROOT).is_file() {
                (Vec::new(), None)
            } else {
                let before = self.klp_store().load()?.applied;
                match self.apply_klp_with(None, applier, host) {
                    Ok(Response::KlpApplied { applied, .. }) => (applied, None),
                    Ok(_) => (Vec::new(), None),
                    Err(e) => {
                        let after = self.klp_store().load().map(|s| s.applied).unwrap_or_default();
                        let newly_applied = after
                            .into_iter()
                            .filter(|a| {
                                !before.iter().any(|b| {
                                    b.id == a.id
                                        && b.arch == a.arch
                                        && b.target_name == a.target_name
                                        && b.target_build_id == a.target_build_id
                                        && b.patch_epoch == a.patch_epoch
                                })
                            })
                            .map(|a| KlpUpdate {
                                id: a.id,
                                arch: a.arch,
                                target_name: a.target_name,
                                target_build_id: a.target_build_id,
                                patch_epoch: a.patch_epoch,
                                status: "applied".into(),
                                why: String::new(),
                            })
                            .collect();
                        (newly_applied, Some(e))
                    }
                }
            }
        };
        for k in &klp_applied {
            installed.push(format!("{} {}", k.id, k.patch_epoch));
        }

        let mut p = ps.load();
        let mut prefs_dirty = false;
        // Installed versions signed by a revoked key: told at once, loudly.
        let revoked: Vec<String> = self.revoked_installed()?.into_iter()
            .filter(|k| !p.announced.contains(&format!("revoked {k}"))).collect();
        if !revoked.is_empty() {
            let title = if revoked.len() == 1 { format!("{} was revoked", revoked[0]) } else { format!("{} installed packages were revoked", revoked.len()) };
            let body = format!("{}\nTheir signing key was revoked by Atrium. Update or remove them in Settings, Updates.", revoked.join("\n"));
            self.praeco_post(praeco::proto::urgency::HIGH, &title, &body);
            p.announced.extend(revoked.iter().map(|k| format!("revoked {k}")));
            prefs_dirty = true;
        }
        let new: Vec<Pending> = waiting.iter().filter(|u| !p.announced.contains(&format!("{} {}", u.id, u.to))).cloned().collect();
        if !new.is_empty() {
            let (title, body) = updates::notice(&new);
            self.praeco_post(praeco::proto::urgency::LOW, &title, &body);
            p.announced.extend(new.iter().map(|u| format!("{} {}", u.id, u.to)));
            prefs_dirty = true;
        }
        for k in &klp_applied {
            let key = format!("klp {} {}", k.id, k.patch_epoch);
            if !p.announced.contains(&key) {
                let (title, body) = updates::klp_applied_notice(&k.id, k.patch_epoch);
                self.praeco_post(praeco::proto::urgency::NORMAL, &title, &body);
                p.announced.push(key);
                prefs_dirty = true;
            }
        }
        if let Some(err) = klp_err {
            eprintln!("opifexd: klp update: {err}");
            let err_key = updates::klp_error_key(&err);
            if !p.announced.contains(&err_key) {
                let (title, body) = updates::klp_error_notice(&err);
                self.praeco_post(praeco::proto::urgency::NORMAL, &title, &body);
                p.announced.retain(|s| !s.starts_with("klp-err "));
                p.announced.push(err_key);
                prefs_dirty = true;
            }
        } else if p.announced.iter().any(|s| s.starts_with("klp-err ")) {
            p.announced.retain(|s| !s.starts_with("klp-err "));
            prefs_dirty = true;
        }

        // Check Atrium catalog for newer boot-key-signed OS releases (`kind = "os"`).
        if catalogs::atrium(&self.state).client.dir.join(oc::ROOT).is_file() {
            let os_res = {
                let _g = self.lock.lock().map_err(|_| "opifexd: lock poisoned".to_string())?;
                self.os_updates_with(host)
            };
            if let Ok((os_updates, _)) = os_res {
                if let Some(latest_avail) = os_updates.iter().find(|o| o.status == "available") {
                    let avail_key = format!("os-avail {}", latest_avail.release);
                    let staged_key = format!("os-staged {}", latest_avail.release);
                    if auto_stage_os && !p.announced.contains(&staged_key) {
                        match self.locked(|| self.apply_os_with(Some(&latest_avail.release), None, None, host, stager)) {
                            Ok(_) => {
                                installed.push(format!("os {}", latest_avail.release));
                                p.announced.push(staged_key);
                                prefs_dirty = true;
                            }
                            Err(e) => eprintln!("opifexd: auto-stage os {}: {e}", latest_avail.release),
                        }
                    } else if !auto_stage_os && !p.announced.contains(&avail_key) {
                        let (title, body) = updates::os_available_notice(&latest_avail.release);
                        self.praeco_post(praeco::proto::urgency::NORMAL, &title, &body);
                        p.announced.push(avail_key);
                        prefs_dirty = true;
                    }
                }
            }
        }

        if prefs_dirty {
            ps.save(&p)?;
        }
        Ok(Response::Ticked { installed, waiting: waiting.len() })
    }

    // ── kind = "klp" catalog inspection, checked unpack, and apply ─────────

    /// Inspect verified `kind = "klp"` releases in the Atrium catalog ONLY
    /// (never third-party catalogs) against `host` arch, running build-id,
    /// `min_epoch`, and recorded `klp_installed.toml` state.
    pub fn klp_updates_with(&self, host: &dyn KlpHost) -> Result<(Vec<KlpUpdate>, u64), String> {
        let klp_state = self.klp_store().load()?;
        let effective_min_epoch = host.min_epoch()?.max(klp_state.min_epoch);
        let cat = catalogs::atrium(&self.state);
        if cat.third_party() {
            return Err("klp: third-party catalogs cannot distribute klp".into());
        }
        if !cat.client.dir.join(oc::ROOT).is_file() {
            return Ok((Vec::new(), effective_min_epoch));
        }
        let (local, root) = (cat.client.local()?, cat.client.root()?);
        // Never silently skip wrong-signer entries: re-verify every entry in catalog.toml.
        for k in &local.klps {
            k.verify_with_root(&root, 0)?;
        }

        let arch = host.arch();
        let mut newest_by_key: std::collections::BTreeMap<(String, String, String), u64> =
            std::collections::BTreeMap::new();
        for k in local.klps.iter().filter(|k| k.arch == arch) {
            let key = (k.id.clone(), k.target_name.clone(), k.target_build_id.clone());
            newest_by_key
                .entry(key)
                .and_modify(|e| *e = (*e).max(k.patch_epoch))
                .or_insert(k.patch_epoch);
        }

        let mut out = Vec::new();
        for k in local.klps.iter().filter(|k| k.arch == arch) {
            let already_applied = klp_state.applied.iter().any(|a| {
                a.id == k.id
                    && a.arch == k.arch
                    && a.target_name == k.target_name
                    && a.target_build_id == k.target_build_id
                    && a.patch_epoch == k.patch_epoch
                    && a.payload_sha256 == k.payload_sha256
            });
            let (status, why) = if already_applied {
                ("applied".to_string(), String::new())
            } else if k.patch_epoch <= effective_min_epoch {
                (
                    "superseded".to_string(),
                    format!("patch_epoch {} <= min_epoch {effective_min_epoch}", k.patch_epoch),
                )
            } else {
                let key = (k.id.clone(), k.target_name.clone(), k.target_build_id.clone());
                if newest_by_key.get(&key).copied().unwrap_or(0) > k.patch_epoch {
                    (
                        "superseded".to_string(),
                        "superseded by newer patch_epoch in catalog".to_string(),
                    )
                } else {
                    match host.target_build_id(&k.target_name)? {
                        None => (
                            "incompatible_build_id".to_string(),
                            format!("target {} is not loaded", k.target_name),
                        ),
                        Some(running) if running != k.decoded_build_id()? => (
                            "incompatible_build_id".to_string(),
                            format!("target {} build-id mismatch", k.target_name),
                        ),
                        Some(_) => ("pending".to_string(), String::new()),
                    }
                }
            };
            out.push(KlpUpdate {
                id: k.id.clone(),
                arch: k.arch.clone(),
                target_name: k.target_name.clone(),
                target_build_id: k.target_build_id.clone(),
                patch_epoch: k.patch_epoch,
                status,
                why,
            });
        }
        Ok((out, effective_min_epoch))
    }

    /// Download, unpack via `opifex-check`, re-hash, and apply pending KLP patch(es).
    pub fn apply_klp_with(
        &self,
        id: Option<&str>,
        applier: &dyn KlpApplier,
        host: &dyn KlpHost,
    ) -> Result<Response, String> {
        let klp_state = self.klp_store().load()?;
        let mut effective_min_epoch = host.min_epoch()?.max(klp_state.min_epoch);
        let cat = catalogs::atrium(&self.state);
        if cat.third_party() {
            return Err("klp: third-party catalogs cannot distribute klp".into());
        }
        if !cat.client.dir.join(oc::ROOT).is_file() {
            return Err("Atrium catalog not synced yet".into());
        }
        let (local, root) = (cat.client.local()?, cat.client.root()?);
        for k in &local.klps {
            k.verify_with_root(&root, 0)?;
        }

        let arch = host.arch();
        let candidates: Vec<oc::boot::KlpCatalogEntry> = if let Some(want_id) = id {
            let entry = local
                .latest_klp(want_id, arch)
                .ok_or_else(|| format!("{want_id}: no klp release for {arch} in the Atrium catalog"))?
                .clone();
            entry.verify_with_root(&root, effective_min_epoch)?;
            let expected_bid = entry.decoded_build_id()?;
            match host.target_build_id(&entry.target_name)? {
                None => {
                    return Err(format!(
                        "{}: target {} is not loaded",
                        entry.id, entry.target_name
                    ));
                }
                Some(running) if running != expected_bid => {
                    return Err(format!(
                        "{}: target {} build-id mismatch",
                        entry.id, entry.target_name
                    ));
                }
                Some(_) => {}
            }
            vec![entry]
        } else {
            let (updates, _) = self.klp_updates_with(host)?;
            let mut pending: Vec<oc::boot::KlpCatalogEntry> = updates
                .into_iter()
                .filter(|u| u.status == "pending")
                .filter_map(|u| {
                    local
                        .klps
                        .iter()
                        .find(|k| {
                            k.id == u.id
                                && k.arch == u.arch
                                && k.target_name == u.target_name
                                && k.target_build_id == u.target_build_id
                                && k.patch_epoch == u.patch_epoch
                        })
                        .cloned()
                })
                .collect();
            pending.sort_by(|a, b| a.patch_epoch.cmp(&b.patch_epoch).then_with(|| a.id.cmp(&b.id)));
            pending
        };

        let mut applied = Vec::new();
        for entry in candidates {
            effective_min_epoch = host.min_epoch()?.max(self.klp_store().load()?.min_epoch);
            self.stage_and_apply_klp(&entry, &root, effective_min_epoch, applier)?;
            let st = self.klp_store().record_applied(KlpInstalledRecord {
                id: entry.id.clone(),
                arch: entry.arch.clone(),
                target_name: entry.target_name.clone(),
                target_build_id: entry.target_build_id.clone(),
                patch_epoch: entry.patch_epoch,
                payload_sha256: entry.payload_sha256.clone(),
                payload_size: entry.payload_size,
                archive_sha256: entry.archive_sha256.clone(),
                signer: entry.signer.clone(),
                applied_at: now(),
            })?;
            effective_min_epoch = effective_min_epoch.max(st.min_epoch);
            applied.push(KlpUpdate {
                id: entry.id,
                arch: entry.arch,
                target_name: entry.target_name,
                target_build_id: entry.target_build_id,
                patch_epoch: entry.patch_epoch,
                status: "applied".into(),
                why: String::new(),
            });
        }
        Ok(Response::KlpApplied {
            applied,
            min_epoch: effective_min_epoch,
        })
    }

    // ── kind = "os" catalog discovery and OS A/B staging ───────────────────

    pub fn os_updates_with(&self, host: &dyn KlpHost) -> Result<(Vec<OsUpdate>, String), String> {
        let running = host.running_os_release();
        let cat = catalogs::atrium(&self.state);
        if cat.third_party() {
            return Err("os: third-party catalogs cannot distribute os releases".into());
        }
        if !cat.client.dir.join(oc::ROOT).is_file() {
            return Ok((Vec::new(), running.unwrap_or_default()));
        }
        let (local, root) = (cat.client.local()?, cat.client.root()?);
        for o in &local.os_releases {
            o.verify_with_root(&root)?;
        }
        let arch = host.arch();
        let mut updates: Vec<OsUpdate> = local
            .os_releases
            .iter()
            .filter(|o| o.arch == arch)
            .map(|o| {
                let status = match running.as_deref() {
                    Some(cur) if oc::version_cmp(&o.release, cur) == std::cmp::Ordering::Greater => {
                        "available"
                    }
                    Some(_) => "current",
                    None => "unknown",
                };
                OsUpdate {
                    id: o.id.clone(),
                    release: o.release.clone(),
                    arch: o.arch.clone(),
                    running_release: running.clone().unwrap_or_default(),
                    has_cas_delta: !o.rootfs_cas_urls.is_empty(),
                    bundle_archive_size: o.bundle_archive_size,
                    status: status.into(),
                }
            })
            .collect();
        updates.sort_by(|a, b| oc::version_cmp(&b.release, &a.release));
        Ok((updates, running.unwrap_or_default()))
    }

    pub fn apply_os_with(
        &self,
        release: Option<&str>,
        slot_a_root: Option<&str>,
        slot_b_root: Option<&str>,
        host: &dyn KlpHost,
        stager: &dyn OsStager,
    ) -> Result<Response, String> {
        let cat = catalogs::atrium(&self.state);
        if cat.third_party() {
            return Err("os: third-party catalogs cannot distribute os releases".into());
        }
        if !cat.client.dir.join(oc::ROOT).is_file() {
            return Err("Atrium catalog not synced yet".into());
        }
        let (local, root) = (cat.client.local()?, cat.client.root()?);
        for o in &local.os_releases {
            o.verify_with_root(&root)?;
        }
        let arch = host.arch();
        let entry = match release {
            Some(rel) => local
                .os_releases
                .iter()
                .find(|o| o.arch == arch && o.release == rel)
                .ok_or_else(|| format!("os release {rel:?} for {arch} not found in Atrium catalog"))?,
            None => local
                .latest_os(arch)
                .ok_or_else(|| format!("no os releases for {arch} in Atrium catalog"))?,
        };
        let signed = entry.verify_with_root(&root)?;

        let archive = self.downloads().join(format!("{}.os.insula", entry.bundle_archive_sha256));
        if !archive.is_file() {
            self.download_checked_urls(
                &entry.id,
                &entry.bundle_urls,
                entry.bundle_archive_size,
                &entry.bundle_archive_sha256,
                &archive,
                false,
            )?;
        }
        let arc_bytes = read_bounded_file(
            &archive,
            1,
            oc::boot::MAX_OS_BUNDLE_ARCHIVE_BYTES as usize,
            "os bundle archive",
        )?;
        if arc_bytes.len() as u64 != entry.bundle_archive_size
            || oc::hex(&Sha256::digest(&arc_bytes)) != entry.bundle_archive_sha256
        {
            let _ = fs::remove_file(&archive);
            return Err("os bundle archive size/sha256 mismatch".into());
        }

        struct DirCleanup(Option<PathBuf>);
        impl Drop for DirCleanup {
            fn drop(&mut self) {
                if let Some(p) = &self.0 {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }
        let unpacked = self.unpack(&archive, entry.bundle_archive_size)?;
        let _unpack_guard = DirCleanup(Some(unpacked.clone()));

        let idx_max = usize::try_from(crate::content::MAX_INDEX)
            .map_err(|_| "os content.index limit overflow".to_string())?;
        let idx_bytes = read_bounded_file(
            &unpacked.join(crate::content::CONTENT_INDEX),
            1,
            idx_max,
            "os content.index",
        )?;
        let idx_text = std::str::from_utf8(&idx_bytes).map_err(|_| "os content.index not UTF-8".to_string())?;
        let content_entries = crate::content::parse_index(idx_text)?;
        for ce in &content_entries {
            if ce.kind == crate::content::Kind::Link {
                return Err(format!("os bundle: symlink not permitted ({})", ce.path));
            }
            if ce.kind == crate::content::Kind::File {
                let canon = format!("/{}", ce.path);
                if !signed.manifest.files.iter().any(|bf| bf.path == canon) {
                    return Err(format!("os bundle: unindexed file {}", ce.path));
                }
            }
        }
        // Scan unpacked tree directly to refuse extra files/symlinks left outside content.index.
        let tree_entries = crate::content::index_tree(&unpacked)?;
        for te in &tree_entries {
            if te.kind == crate::content::Kind::Link {
                return Err(format!("os bundle: symlink present in tree ({})", te.path));
            }
            if !content_entries.iter().any(|ce| ce.kind == te.kind && ce.path == te.path) {
                return Err(format!("os bundle: unindexed tree entry {}", te.path));
            }
        }

        let has_rfs = signed
            .manifest
            .files
            .iter()
            .any(|bf| bf.path == "/boot/kernel/rootfs.manifest");
        let has_cas = !entry.rootfs_cas_urls.is_empty();
        if has_rfs != has_cas {
            return Err(
                "os bundle: boot.manifest rootfs.manifest presence disagrees with catalog rootfs_cas_*"
                    .into(),
            );
        }

        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let meta_dir = create_unique_0700_dir(&self.state, "os-apply-meta")?;
        let _meta_guard = DirCleanup(Some(meta_dir.clone()));
        let staged_bundle = meta_dir.join("bundle");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&staged_bundle)
            .map_err(|e| format!("{}: {e}", staged_bundle.display()))?;

        let mut rfs_bytes: Option<Vec<u8>> = None;
        for bf in &signed.manifest.files {
            let rel = bf.path.trim_start_matches('/');
            let src = unpacked.join(rel);
            let src_meta = fs::symlink_metadata(&src).map_err(|e| format!("{}: {e}", bf.path))?;
            if !src_meta.file_type().is_file() {
                return Err(format!("os bundle: {} is not a regular file", bf.path));
            }
            let data = read_bounded_file(
                &src,
                0,
                oc::boot::MAX_OS_BUNDLE_ARCHIVE_BYTES as usize,
                &bf.path,
            )?;
            let got: oc::Hash = Sha256::digest(&data).into();
            if got != bf.sha256 {
                return Err(format!("os bundle: {} hash differs from signed boot.manifest", bf.path));
            }
            if bf.path == "/boot/kernel/rootfs.manifest" {
                rfs_bytes = Some(data.clone());
            }
            let dst = staged_bundle.join(rel);
            let mode = if (src_meta.permissions().mode() & 0o100) != 0 {
                0o755
            } else {
                0o644
            };
            oc::cas::write_blob_atomic(&dst, &data, mode)?;
        }

        if has_rfs {
            let rm_bytes = rfs_bytes.as_deref().ok_or("os bundle: missing rootfs.manifest")?;
            let rm = oc::boot::RootfsManifest::parse(rm_bytes)?;
            let expected_idx_sha = oc::unhex32_lower(&entry.rootfs_cas_index_sha256)
                .ok_or("os bundle: invalid rootfs_cas_index_sha256")?;
            if rm.cas_index_sha256 != Some(expected_idx_sha)
                || rm.cas_index_size != Some(entry.rootfs_cas_index_size)
            {
                return Err(
                    "os bundle: signed rootfs.manifest cas_index disagrees with catalog entry"
                        .into(),
                );
            }
        }

        let man_path = meta_dir.join("boot.manifest");
        let sig_path = meta_dir.join("boot.manifest.sig");
        oc::cas::write_blob_atomic(&man_path, entry.boot_manifest.as_bytes(), 0o600)?;
        oc::cas::write_blob_atomic(&sig_path, entry.boot_manifest_sig.as_bytes(), 0o600)?;

        let eff_slot_a = slot_a_root.or(if has_cas { Some("/dev/gpt/atrium-root-a") } else { None });
        let eff_slot_b = slot_b_root.or(if has_cas { Some("/dev/gpt/atrium-root-b") } else { None });
        let mut last_err = None;
        let urls: Vec<Option<&str>> = if entry.rootfs_cas_urls.is_empty() {
            vec![None]
        } else {
            entry.rootfs_cas_urls.iter().map(|u| Some(u.as_str())).collect()
        };
        for cas_u in urls {
            match self.stage_os_with(
                &staged_bundle,
                &man_path,
                &sig_path,
                None,
                None,
                None,
                None,
                cas_u,
                None,
                eff_slot_a,
                eff_slot_b,
                Some(&format!("catalog os {}", entry.release)),
                stager,
            ) {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    if e.starts_with("stage-os: atrium-liveupd")
                        || e.starts_with("stage-os: unindexed seed")
                        || e.starts_with("stage-os: live seed")
                    {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| "os-apply failed".into()))
    }

    /// Verify a signed `boot.manifest` + optional lockstep rootfs paths against
    /// `self.root_toml` (requiring a key with `roles == ["boot"]`), fetch any missing
    /// CAS chunks via `opifex-fetch` when `rootfs_cas_url` is set, and invoke `OsStager`.
    #[allow(clippy::too_many_arguments)]
    pub fn stage_os_with(
        &self,
        bundle_dir: &Path,
        manifest_path: &Path,
        sig_path: &Path,
        rootfs_image: Option<&Path>,
        rootfs_chunks_dir: Option<&Path>,
        rootfs_cas_index: Option<&Path>,
        rootfs_cas_store: Option<&Path>,
        rootfs_cas_url: Option<&str>,
        rootfs_seed: Option<&Path>,
        slot_a_root: Option<&str>,
        slot_b_root: Option<&str>,
        reason: Option<&str>,
        stager: &dyn OsStager,
    ) -> Result<Response, String> {
        validate_staged_dir_arg(bundle_dir, "os bundle_dir")?;
        validate_staged_arg(manifest_path, "os boot.manifest")?;
        validate_staged_arg(sig_path, "os boot.manifest.sig")?;
        validate_staged_arg(&self.root_toml, "os root.toml")?;

        let cas_requested = rootfs_cas_index.is_some()
            || rootfs_cas_store.is_some()
            || rootfs_cas_url.is_some();
        let rootfs_modes = usize::from(rootfs_image.is_some())
            + usize::from(rootfs_chunks_dir.is_some())
            + usize::from(cas_requested);
        if rootfs_modes > 1 {
            return Err(
                "stage-os: pass only one of rootfs_image, rootfs_chunks_dir, or CAS options".into(),
            );
        }
        if let Some(img) = rootfs_image {
            validate_staged_arg(img, "os rootfs_image")?;
        }
        if let Some(cdir) = rootfs_chunks_dir {
            validate_staged_dir_arg(cdir, "os rootfs_chunks_dir")?;
        }
        if cas_requested {
            if let Some(url) = rootfs_cas_url {
                if !fetch::plain_https(url) {
                    return Err("stage-os: rootfs_cas_url must be a plain https URL".into());
                }
                if rootfs_cas_store.is_some() {
                    return Err(
                        "stage-os: cannot combine rootfs_cas_url with rootfs_cas_store".into(),
                    );
                }
                if let Some(idx) = rootfs_cas_index {
                    validate_staged_arg(idx, "os rootfs_cas_index")?;
                }
            } else {
                let (Some(idx), Some(store)) = (rootfs_cas_index, rootfs_cas_store) else {
                    return Err("stage-os: offline CAS requires both rootfs_cas_index and rootfs_cas_store".into());
                };
                validate_staged_arg(idx, "os rootfs_cas_index")?;
                validate_staged_dir_arg(store, "os rootfs_cas_store")?;
            }
            if let Some(seed) = rootfs_seed {
                validate_seed_arg(seed, "os rootfs_seed")?;
            }
        } else if rootfs_seed.is_some() {
            return Err("stage-os: rootfs_seed requires CAS rootfs options".into());
        }

        if rootfs_modes == 1 {
            let (Some(a), Some(b)) = (slot_a_root, slot_b_root) else {
                return Err("stage-os: rootfs updates require both slot_a_root and slot_b_root".into());
            };
            validate_dev_arg(a, "slot_a_root")?;
            validate_dev_arg(b, "slot_b_root")?;
            if a == b {
                return Err("stage-os: slot_a_root and slot_b_root must be distinct".into());
            }
        }
        if let Some(r) = reason {
            if r.len() > 256 || r.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err("stage-os: invalid reason string".into());
            }
        }

        let root_text = fs::read_to_string(&self.root_toml)
            .map_err(|e| format!("{}: {e}", self.root_toml.display()))?;
        let root = oc::Root::parse(&root_text)?;
        let m_bytes = read_bounded_file(
            manifest_path,
            1,
            oc::boot::MAX_BOOT_MANIFEST_BYTES,
            "boot.manifest",
        )?;
        let m_text = std::str::from_utf8(&m_bytes)
            .map_err(|_| "boot.manifest is not valid UTF-8".to_string())?;
        let s_bytes = read_bounded_file(
            sig_path,
            1,
            oc::boot::MAX_SIG_LINE_BYTES,
            "boot.manifest.sig",
        )?;
        let s_text = std::str::from_utf8(&s_bytes)
            .map_err(|_| "boot.manifest.sig is not valid UTF-8".to_string())?;

        let signed = oc::boot::SignedBootManifest::parse_and_verify(m_text, s_text, &root)?;
        let key = root
            .key(&signed.signer)
            .ok_or("boot.manifest: signer missing from root.toml")?;
        if key.roles.as_slice() != ["boot"] {
            return Err("boot.manifest: signer key must carry exclusively the 'boot' role".into());
        }
        if rootfs_modes == 0
            && signed
                .manifest
                .files
                .iter()
                .any(|bf| bf.path == "/boot/kernel/rootfs.manifest")
        {
            return Err(
                "stage-os: boot.manifest lists /boot/kernel/rootfs.manifest; rootfs update options required"
                    .into(),
            );
        }

        struct CasStageGuard(Option<PathBuf>);
        impl Drop for CasStageGuard {
            fn drop(&mut self) {
                if let Some(p) = &self.0 {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }
        let mut _cas_guard = CasStageGuard(None);
        let mut eff_cas_index: Option<PathBuf> = rootfs_cas_index.map(Path::to_path_buf);
        let mut eff_cas_store: Option<PathBuf> = rootfs_cas_store.map(Path::to_path_buf);
        let mut fetched_unique = 0u64;
        let mut wire_bytes_fetched = 0u64;
        let mut retry_ctx: Option<(
            fetch::Fetcher,
            String,
            oc::cas::CasIndex,
            PathBuf,
            Option<PathBuf>,
            u64,
            usize,
        )> = None;

        if let Some(cas_url) = rootfs_cas_url {
            let (rm_bytes, rm_sha_expected) = find_signed_rootfs_manifest(bundle_dir, &signed.manifest)?;
            let got_rm_sha: oc::Hash = Sha256::digest(&rm_bytes).into();
            if got_rm_sha != rm_sha_expected {
                return Err("stage-os: bundle rootfs.manifest differs from signed boot.manifest".into());
            }
            let rm = oc::boot::RootfsManifest::parse(&rm_bytes)?;
            if rm.release != signed.manifest.release {
                return Err("stage-os: rootfs.manifest release disagrees with boot.manifest".into());
            }
            let (Some(cas_idx_sha), Some(cas_idx_size)) = (rm.cas_index_sha256, rm.cas_index_size) else {
                return Err("stage-os: rootfs.manifest missing cas_index_sha256/cas_index_size".into());
            };
            let cas_idx_sha_hex = oc::hex(&cas_idx_sha);
            let rm_size = rm.size;
            let rm_sha = rm.sha256;

            use std::os::unix::fs::DirBuilderExt;
            let stage_root = create_unique_0700_dir(&self.state, "cas-stage")?;
            _cas_guard = CasStageGuard(Some(stage_root.clone()));

            let mut net = fetch::Fetcher::new(self.fetch_cmd.clone());
            let cas_idx_usize = usize::try_from(cas_idx_size).map_err(|_| "casidx size overflow")?;
            let idx_bytes = if let Some(idx_p) = rootfs_cas_index {
                read_bounded_file(idx_p, cas_idx_usize, cas_idx_usize, "casidx")?
            } else {
                let idx_rel = oc::cas::CasIndex::index_rel_path(&cas_idx_sha_hex)?;
                let idx_url = fetch::join(cas_url, &idx_rel);
                net.get(&idx_url, cas_idx_size)?
            };
            if idx_bytes.len() as u64 != cas_idx_size
                || <[u8; 32]>::from(Sha256::digest(&idx_bytes)) != cas_idx_sha
            {
                return Err("stage-os: fetched CAS index does not match signed rootfs.manifest".into());
            }
            let idx_text = std::str::from_utf8(&idx_bytes)
                .map_err(|_| "stage-os: CAS index is not valid UTF-8".to_string())?;
            let cas_index = oc::cas::CasIndex::parse(idx_text)?;
            if cas_index.target_size != rm_size || cas_index.target_sha256 != rm_sha {
                return Err("stage-os: CAS index target differs from signed rootfs.manifest".into());
            }

            let staged_idx_path = stage_root.join("target.casidx");
            oc::cas::write_blob_atomic(&staged_idx_path, &idx_bytes, 0o600)?;
            let staged_store_dir = stage_root.join("store");
            fs::DirBuilder::new().mode(0o700).create(&staged_store_dir).map_err(|e| e.to_string())?;

            let wanted = cas_index.unique_hashes();
            let mut seed_index = oc::cas::SeedIndex::default();
            let detected_seed = match rootfs_seed {
                Some(p) => Some(p.to_path_buf()),
                None => slot_a_root
                    .and_then(|a| slot_b_root.and_then(|b| detect_active_slot_dev(a, b)))
                    .map(PathBuf::from),
            };
            if let Some(sp) = detected_seed.as_deref() {
                if let Ok(sf) = oc::cas::open_readonly_nofollow(sp) {
                    let _ = seed_index.index_reader(0, sf, cas_index.cdc, &wanted, rm_size);
                }
            }

            let mut seen_fetch = std::collections::HashSet::new();
            let missing_refs: Vec<oc::cas::CasChunkRef> = cas_index
                .chunks
                .iter()
                .filter(|ch| !seed_index.contains(&ch.sha256) && seen_fetch.insert(ch.sha256))
                .cloned()
                .collect();
            let (cnt, wire_b) = prefetch_cas_chunks_to_store(
                &mut net,
                cas_url,
                cas_index.encoding,
                &missing_refs,
                &staged_store_dir,
            )?;
            fetched_unique = cnt;
            wire_bytes_fetched = wire_b;

            eff_cas_index = Some(staged_idx_path);
            eff_cas_store = Some(staged_store_dir.clone());
            retry_ctx = Some((
                net,
                cas_url.to_string(),
                cas_index,
                staged_store_dir,
                detected_seed,
                rm_size,
                wanted.len(),
            ));
        }

        const MAX_SEED_MUTATION_RETRIES: usize = 3;
        let mut retries = 0usize;
        let summary = loop {
            let stage_res = stager.stage_os(&OsStageArgs {
                bundle_dir,
                manifest: manifest_path,
                sig: sig_path,
                root_toml: &self.root_toml,
                rootfs_image,
                rootfs_chunks_dir,
                rootfs_cas_index: eff_cas_index.as_deref(),
                rootfs_cas_store: eff_cas_store.as_deref(),
                rootfs_seed,
                slot_a_root,
                slot_b_root,
                reason,
            });
            match stage_res {
                Ok(s) => break s,
                Err(e) => {
                    let Some(missing_hash) = oc::cas::extract_missing_seed_chunk_hash(&e) else {
                        return Err(e);
                    };
                    let Some((net, cas_url, cas_index, staged_store_dir, detected_seed, rm_size, _)) =
                        retry_ctx.as_mut()
                    else {
                        return Err(e);
                    };
                    if retries >= MAX_SEED_MUTATION_RETRIES {
                        return Err(format!("{e} (exhausted {MAX_SEED_MUTATION_RETRIES} live-seed retries)"));
                    }
                    // Verify reported hash is actually listed in our verified CasIndex.
                    if !cas_index.chunks.iter().any(|c| c.sha256 == missing_hash) {
                        return Err(format!("{e} (unindexed seed chunk retry refused)"));
                    }
                    retries += 1;

                    let wanted = cas_index.unique_hashes();
                    let mut fresh_seed_idx = oc::cas::SeedIndex::default();
                    if let Some(sp) = detected_seed.as_deref() {
                        if let Ok(sf) = oc::cas::open_readonly_nofollow(sp) {
                            let _ = fresh_seed_idx.index_reader(0, sf, cas_index.cdc, &wanted, *rm_size);
                        }
                    }

                    let mut seen_retry = std::collections::HashSet::new();
                    let mut retry_refs = Vec::new();
                    for ch in &cas_index.chunks {
                        if !seen_retry.insert(ch.sha256) {
                            continue;
                        }
                        if ch.sha256 != missing_hash && fresh_seed_idx.contains(&ch.sha256) {
                            continue;
                        }
                        let rel = oc::cas::CasIndex::chunk_rel_path(&ch.sha256, cas_index.encoding);
                        if oc::cas::open_rel_regular_file_nofollow(staged_store_dir, &rel).is_ok() {
                            continue;
                        }
                        retry_refs.push(ch.clone());
                    }
                    let (rcnt, rwire) = prefetch_cas_chunks_to_store(
                        net,
                        cas_url,
                        cas_index.encoding,
                        &retry_refs,
                        staged_store_dir,
                    )?;
                    fetched_unique = fetched_unique.saturating_add(rcnt);
                    wire_bytes_fetched = wire_bytes_fetched.saturating_add(rwire);
                }
            }
        };

        let fetched_note = match retry_ctx {
            Some((_, _, _, _, _, _, uniq_total)) => format!(
                " [cas fetched {}/{} unique chunks, {} wire B{}]",
                fetched_unique,
                uniq_total,
                wire_bytes_fetched,
                if retries > 0 {
                    format!(", live_seed_retries={retries}")
                } else {
                    String::new()
                }
            ),
            None => String::new(),
        };
        let summary = format!("{summary}{fetched_note}");
        let (title, body) = updates::os_staged_notice(&signed.manifest.release);
        self.praeco_post(praeco::proto::urgency::NORMAL, &title, &body);
        Ok(Response::OsStaged {
            release: signed.manifest.release,
            summary,
        })
    }

    fn stage_and_apply_klp(
        &self,
        entry: &oc::boot::KlpCatalogEntry,
        root: &oc::Root,
        min_epoch: u64,
        applier: &dyn KlpApplier,
    ) -> Result<(), String> {
        use std::os::unix::fs::DirBuilderExt;

        entry.verify_with_root(root, min_epoch)?;
        entry.require_archive()?;
        let expected_env = entry.decode_and_check_envelope()?;

        let archive = self.downloads().join(format!("{}.insula", entry.archive_sha256));
        if !archive.is_file() {
            self.download_checked_urls(
                &entry.id,
                &entry.urls,
                entry.archive_size,
                &entry.archive_sha256,
                &archive,
                false,
            )?;
        }

        let archive_bytes = read_bounded_file(
            &archive,
            1,
            oc::boot::MAX_KLP_PACKED_ARCHIVE_BYTES as usize,
            "klp archive",
        )?;
        if archive_bytes.len() as u64 != entry.archive_size
            || oc::hex(&Sha256::digest(&archive_bytes)) != entry.archive_sha256
        {
            let _ = fs::remove_file(&archive);
            return Err(format!(
                "{}: the klp archive is not the one the catalog names (removed)",
                entry.id
            ));
        }

        let unpack_dir = self.unpack(&archive, archive_bytes.len() as u64)?;
        let stage_base = self.state.join("klp-stage");
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(&stage_base);
        static KLP_STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = KLP_STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage_dir = stage_base.join(format!("job-{}-{}-{seq}", std::process::id(), now()));

        let res = (|| {
            let idx_bytes = read_bounded_file(
                &unpack_dir.join(crate::content::CONTENT_INDEX),
                1,
                64 * 1024,
                "content.index",
            )?;
            let idx_text = std::str::from_utf8(&idx_bytes)
                .map_err(|_| format!("{}: content.index is not UTF-8", entry.id))?;
            if !entry.content.is_empty() && crate::content::digest_text(idx_text) != entry.content {
                return Err(format!(
                    "{}: content.index differs from the catalog entry",
                    entry.id
                ));
            }
            let entries = crate::content::parse_index(idx_text)?;
            let mut ko_name: Option<String> = None;
            let mut sig_name: Option<String> = None;
            for e in &entries {
                if e.kind != crate::content::Kind::File || e.path.contains('/') {
                    return Err(format!(
                        "{}: klp package forbids directories, symlinks, and nested paths ({})",
                        entry.id, e.path
                    ));
                }
                if e.mode & 0o7000 != 0 {
                    return Err(format!("{}: setuid/setgid/sticky bit refused", e.path));
                }
                if e.path.ends_with(".klp.ko") && ko_name.is_none() {
                    if e.size == 0 || e.size > MAX_KLP_ELF_BYTES as u64 {
                        return Err(format!("{}: .klp.ko size out of bounds", entry.id));
                    }
                    ko_name = Some(e.path.clone());
                } else if e.path.ends_with(".sig") && sig_name.is_none() {
                    if e.size == 0 || e.size > MAX_KLP_SIG_BYTES as u64 {
                        return Err(format!("{}: .sig size out of bounds", entry.id));
                    }
                    sig_name = Some(e.path.clone());
                } else {
                    return Err(format!("{}: unexpected entry {} in klp archive", entry.id, e.path));
                }
            }
            let (Some(ko_name), Some(sig_name)) = (ko_name, sig_name) else {
                return Err(format!(
                    "{}: klp archive must contain exactly one .klp.ko and one .sig",
                    entry.id
                ));
            };

            // Reject any unindexed file or symlink left inside unpack_dir.
            for item in fs::read_dir(&unpack_dir).map_err(|e| e.to_string())? {
                let item = item.map_err(|e| e.to_string())?;
                let fname = item.file_name().to_string_lossy().into_owned();
                if fname != ko_name && fname != sig_name && fname != crate::content::CONTENT_INDEX {
                    return Err(format!(
                        "{}: unindexed file {fname} in unpacked klp archive",
                        entry.id
                    ));
                }
            }

            fs::DirBuilder::new()
                .mode(0o700)
                .create(&stage_dir)
                .map_err(|e| format!("{}: {e}", stage_dir.display()))?;
            crate::content::place(&unpack_dir, &stage_dir, &entries)?;

            let staged_ko = stage_dir.join(&ko_name);
            let staged_sig = stage_dir.join(&sig_name);
            let ko_bytes = read_bounded_file(&staged_ko, 4, MAX_KLP_ELF_BYTES, ".klp.ko")?;
            let sig_bytes = read_bounded_file(&staged_sig, 1, MAX_KLP_SIG_BYTES, ".sig")?;

            if ko_bytes.get(0..4) != Some(b"\x7fELF") {
                return Err(format!("{}: .klp.ko payload is not an ELF object", entry.id));
            }
            if ko_bytes.len() as u64 != entry.payload_size
                || oc::hex(&Sha256::digest(&ko_bytes)) != entry.payload_sha256
            {
                return Err(format!(
                    "{}: staged .klp.ko payload differs from catalog digest",
                    entry.id
                ));
            }
            if sig_bytes.as_slice() != expected_env.as_slice() {
                return Err(format!(
                    "{}: staged .sig envelope differs from verified catalog envelope",
                    entry.id
                ));
            }
            oc::boot::verify_klp_artifact(&ko_bytes, &sig_bytes, root)?;

            applier.apply_klp(&staged_ko, &staged_sig, entry)
        })();

        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&unpack_dir);
        res
    }

    fn download_checked_urls(
        &self,
        id: &str,
        urls: &[String],
        size: u64,
        sha256: &str,
        to: &Path,
        third_party: bool,
    ) -> Result<(), String> {
        let mut net = fetch::Fetcher::new(if third_party {
            self.fetch_any_cmd.clone()
        } else {
            self.fetch_cmd.clone()
        });
        let mut why = Vec::new();
        for url in urls {
            match net.get(url, size) {
                Ok(b) if b.len() as u64 == size && oc::hex(&Sha256::digest(&b)) == sha256 => {
                    use std::io::Write;
                    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
                    static DL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    let dl_dir = self.downloads();
                    if !dl_dir.exists() {
                        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dl_dir).map_err(|e| e.to_string())?;
                    }
                    let seq = DL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let tmp = dl_dir.join(format!(".part-{}-{seq}", std::process::id()));
                    let mut f = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&tmp)
                        .map_err(|e| format!("{}: {e}", tmp.display()))?;
                    if let Err(e) = f.write_all(&b).and_then(|_| f.sync_all()) {
                        let _ = fs::remove_file(&tmp);
                        return Err(format!("{}: {e}", to.display()));
                    }
                    drop(f);
                    fs::rename(&tmp, to).map_err(|e| {
                        let _ = fs::remove_file(&tmp);
                        format!("{}: {e}", to.display())
                    })?;
                    return Ok(());
                }
                Ok(_) => why.push(format!("{url}: not the archive the catalog names")),
                Err(e) => why.push(e),
            }
        }
        Err(format!(
            "{id}: download failed: {}",
            if why.is_empty() { "no URLs".into() } else { why.join("; ") }
        ))
    }

    /// Fetch `r`'s archive from its URLs (or CAS delta mirrors when declared) into `to`,
    /// checked by size and hash before it is kept.
    pub(crate) fn download_from(&self, r: &oc::Release, to: &Path, third_party: bool) -> Result<(), String> {
        let old = self.store().get(&r.id).ok().flatten();
        let seeds = self.collect_seed_paths(&r.id, old.as_ref());
        self.download_from_with_seed(r, &seeds, to, third_party).map(|_| ())
    }

    pub fn collect_seed_paths(&self, id: &str, old: Option<&Record>) -> Vec<PathBuf> {
        const MAX_SEED_FILES: usize = 4096;
        const MAX_SEED_DIRS: usize = 1024;
        const MAX_SEED_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
        let mut out = Vec::new();
        let mut total_bytes = 0u64;

        if let Some(rec) = old {
            if !rec.archive_sha256.is_empty() && oc::unhex32(&rec.archive_sha256).is_some() {
                let p = self.downloads().join(format!("{}.insula", rec.archive_sha256));
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if meta.file_type().is_file() && meta.len() > 0 && meta.len() <= MAX_SEED_TOTAL_BYTES {
                        total_bytes = total_bytes.saturating_add(meta.len());
                        out.push(p);
                    }
                }
            }
        }

        let valid_id = !id.is_empty()
            && id != "."
            && id != ".."
            && id.len() <= 128
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !valid_id {
            return out;
        }
        let mut dirs = Vec::new();
        let mut dirs_visited = 0usize;
        for base in [self.root.join("apps").join(id), self.root.join("runtimes").join(id)] {
            if let Ok(meta) = fs::symlink_metadata(&base) {
                if meta.file_type().is_dir() {
                    dirs.push(base);
                }
            }
        }
        while let Some(dir) = dirs.pop() {
            if out.len() >= MAX_SEED_FILES
                || total_bytes >= MAX_SEED_TOTAL_BYTES
                || dirs_visited >= MAX_SEED_DIRS
            {
                break;
            }
            dirs_visited += 1;
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            let mut entries: Vec<PathBuf> = rd.flatten().take(MAX_SEED_FILES).map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                if out.len() >= MAX_SEED_FILES || total_bytes >= MAX_SEED_TOTAL_BYTES {
                    break;
                }
                let Ok(meta) = fs::symlink_metadata(&p) else { continue };
                if meta.file_type().is_dir() {
                    if dirs.len() < MAX_SEED_DIRS {
                        dirs.push(p);
                    }
                } else if meta.file_type().is_file() && meta.len() > u64::from(oc::cas::DEFAULT_MIN_CHUNK) {
                    let next = total_bytes.saturating_add(meta.len());
                    if next <= MAX_SEED_TOTAL_BYTES {
                        total_bytes = next;
                        out.push(p);
                    }
                }
            }
        }
        out
    }

    pub fn download_from_with_seed(
        &self,
        r: &oc::Release,
        seed_paths: &[PathBuf],
        to: &Path,
        third_party: bool,
    ) -> Result<Option<oc::cas::CasDeltaStats>, String> {
        let mut cas_errs: Vec<String> = Vec::new();
        if !r.cas_urls.is_empty() && !r.cas_index_sha256.is_empty() && r.cas_index_size > 0 {
            if let Some(exp_idx_sha) = oc::unhex32_lower(&r.cas_index_sha256) {
                if r.cas_index_size <= oc::cas::MAX_CAS_INDEX_BYTES as u64 {
                    if let Some(exp_arc_sha) = oc::unhex32(&r.archive_sha256) {
                        for cas_base in &r.cas_urls {
                            if !fetch::plain_https(cas_base) {
                                cas_errs.push(format!("{cas_base}: not a plain https CAS URL"));
                                continue;
                            }
                            match self.try_download_cas_delta(
                                cas_base,
                                r.cas_index_size,
                                &exp_idx_sha,
                                &r.cas_index_sha256,
                                r.archive_size,
                                &exp_arc_sha,
                                seed_paths,
                                to,
                                third_party,
                            ) {
                                Ok(stats) => return Ok(Some(stats)),
                                Err(e) => cas_errs.push(format!("{cas_base}: {e}")),
                            }
                        }
                    }
                } else {
                    cas_errs.push("cas_index_size exceeds bound".into());
                }
            } else {
                cas_errs.push("invalid cas_index_sha256".into());
            }
        }

        self.download_checked_urls(&r.id, &r.urls, r.archive_size, &r.archive_sha256, to, third_party)
            .map(|()| None)
            .map_err(|full_err| {
                if cas_errs.is_empty() {
                    full_err
                } else {
                    format!("{full_err} (cas delta fallback: {})", cas_errs.join("; "))
                }
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_download_cas_delta(
        &self,
        cas_base: &str,
        idx_size: u64,
        idx_sha: &oc::Hash,
        idx_sha_hex: &str,
        archive_size: u64,
        archive_sha: &oc::Hash,
        seed_paths: &[PathBuf],
        to: &Path,
        third_party: bool,
    ) -> Result<oc::cas::CasDeltaStats, String> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        struct NetFetcherChunkAdapter<'a> {
            net: &'a mut fetch::Fetcher,
            cas_base: &'a str,
            prefetch_store: &'a Path,
        }
        impl oc::cas::ChunkFetcher for NetFetcherChunkAdapter<'_> {
            fn fetch_chunk(
                &mut self,
                sha256: &oc::Hash,
                expected_size: u32,
                encoding: oc::cas::ChunkEncoding,
            ) -> Result<Vec<u8>, String> {
                let rel = oc::cas::CasIndex::chunk_rel_path(sha256, encoding);
                let max_wire = oc::cas::CasIndex::max_wire_bytes(expected_size, encoding);
                if let Ok(mut pf) = oc::cas::open_rel_regular_file_nofollow(self.prefetch_store, &rel) {
                    let mut wire = Vec::new();
                    if pf.by_ref().take(max_wire + 1).read_to_end(&mut wire).is_ok()
                        && (wire.len() as u64) <= max_wire
                    {
                        return Ok(wire);
                    }
                }
                let url = fetch::join(self.cas_base, &rel);
                self.net.get(&url, max_wire)
            }
        }

        let mut net = fetch::Fetcher::new(if third_party {
            self.fetch_any_cmd.clone()
        } else {
            self.fetch_cmd.clone()
        });
        let idx_rel = oc::cas::CasIndex::index_rel_path(idx_sha_hex)?;
        let idx_url = fetch::join(cas_base, &idx_rel);
        let idx_bytes = net.get(&idx_url, idx_size)?;
        if idx_bytes.len() as u64 != idx_size
            || <[u8; 32]>::from(Sha256::digest(&idx_bytes)) != *idx_sha
        {
            return Err("fetched CAS index size or sha256 mismatch".into());
        }
        let idx_text = std::str::from_utf8(&idx_bytes)
            .map_err(|_| "fetched CAS index is not valid UTF-8".to_string())?;
        let cas_index = oc::cas::CasIndex::parse(idx_text)?;
        if cas_index.target_size != archive_size || cas_index.target_sha256 != *archive_sha {
            return Err("CAS index target size/sha256 disagrees with catalog entry".into());
        }

        let wanted = cas_index.unique_hashes();
        let mut seed_index = oc::cas::SeedIndex::default();
        let mut usable_seeds = Vec::new();
        let mut seed_budget = 512 * 1024 * 1024_u64;
        for sp in seed_paths {
            if seed_budget == 0 {
                break;
            }
            if let Ok(f) = oc::cas::open_readonly_nofollow(sp) {
                let s_idx = usable_seeds.len();
                if let Ok((_, scanned)) =
                    seed_index.index_reader_with_bytes(s_idx, f, cas_index.cdc, &wanted, seed_budget)
                {
                    seed_budget = seed_budget.saturating_sub(scanned);
                    usable_seeds.push(sp.clone());
                }
            }
        }

        let dl_dir = self.downloads();
        match fs::symlink_metadata(&dl_dir) {
            Ok(m) if !m.file_type().is_dir() => return Err("dl path is not a directory".into()),
            Ok(_) => {}
            Err(_) => fs::DirBuilder::new().recursive(true).mode(0o700).create(&dl_dir).map_err(|e| e.to_string())?,
        }
        let cas_cache = self.cas_cache();
        static CAS_DL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = CAS_DL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dl_dir.join(format!(".cas-part-{}-{seq}", std::process::id()));
        struct TempFileGuard(Option<PathBuf>);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                if let Some(p) = &self.0 {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let mut tmp_guard = TempFileGuard(Some(tmp.clone()));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;

        struct TempDirGuard(Option<PathBuf>);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                if let Some(p) = &self.0 {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }
        let prefetch_dir = create_unique_0700_dir(&self.state, "cas-app-prefetch")?;
        let _prefetch_guard = TempDirGuard(Some(prefetch_dir.clone()));

        let mut seen_prefetch = std::collections::HashSet::new();
        let missing_refs: Vec<oc::cas::CasChunkRef> = cas_index
            .chunks
            .iter()
            .filter(|ch| {
                !seed_index.contains(&ch.sha256)
                    && !oc::cas::has_cached_chunk(&cas_cache, &ch.sha256, ch.size)
                    && seen_prefetch.insert(ch.sha256)
            })
            .cloned()
            .collect();
        let _ = prefetch_cas_chunks_to_store(
            &mut net,
            cas_base,
            cas_index.encoding,
            &missing_refs,
            &prefetch_dir,
        )?;

        let stats = {
            let mut seed_src = oc::cas::FileSeedSource::new(usable_seeds);
            let mut adapter = NetFetcherChunkAdapter {
                net: &mut net,
                cas_base,
                prefetch_store: &prefetch_dir,
            };
            let stats = oc::cas::reassemble_to_writer(
                &cas_index,
                &seed_index,
                &mut seed_src,
                &mut adapter,
                Some(&cas_cache),
                &mut f,
            )?;
            use std::io::Write;
            f.flush().and_then(|_| f.sync_all()).map_err(|e| e.to_string())?;
            stats
        };
        drop(f);

        // Re-verify full assembled file from disk before atomically publishing to `to`.
        let mut rf = oc::cas::open_readonly_nofollow(&tmp)?;
        let mut hasher = Sha256::new();
        let mut total_read = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let k = rf.read(&mut buf).map_err(|e| e.to_string())?;
            if k == 0 {
                break;
            }
            hasher.update(&buf[..k]);
            total_read = total_read.saturating_add(k as u64);
        }
        drop(rf);
        if total_read != archive_size || <[u8; 32]>::from(hasher.finalize()) != *archive_sha {
            return Err("reassembled CAS archive failed final readback check".into());
        }
        fs::rename(&tmp, to).map_err(|e| format!("{}: {e}", to.display()))?;
        tmp_guard.0 = None;
        Ok(stats)
    }

    fn install_catalog(&self, id: &str, approved: Option<&str>, uid: u32) -> Result<Response, String> {
        if let Some(update) = self.runtime_only(id, uid)? { return update.apply(self,approved); }
        let (cat, local, r) = self.find(id, uid).map_err(|e| e.replace("not in the catalog", "not in the catalog for this machine"))?;
        let root = cat.client.root()?;
        let pubrec = local.publishers.iter().find(|p| !r.publisher.is_empty() && p.id == r.publisher).cloned();
        if cat.third_party() && r.kind != "app" {
            return Err(format!("{id}: catalogs people add carry apps only"));
        }
        if !["app", "font", "layer", "driver", "firmware"].contains(&r.kind.as_str()) {
            return Err(format!("{id}: a {} (not installed by opifexd yet)", r.kind));
        }
        // The sheet asks for anyone, and only apps and fonts are anyone's to
        // install (§7.6, decision 11); the rest is an administrator's.
        if approved.is_some() && uid != 0 && !["app", "font"].contains(&r.kind.as_str()) {
            return Err(format!("{id}: a {} is installed by an administrator", r.kind));
        }
        let old = self.store().get(id)?;
        let (owner,plan) = if r.kind == "app" { self.app_plan(&r.manifest,uid,old.as_ref())? } else { (uid,Vec::new()) };
        if approved.is_none() && !plan.is_empty() && old.as_ref().is_none_or(|rec|
            updates::caps(&r.manifest).iter().filter(|s| s.starts_with("runtime:")).any(|s| !rec.runtimes.iter().any(|p| p.requirement.authority() == *s))
            || shared_runtime::changes(&plan,&rec.runtimes).1) {
            return Err("new shared runtime authority requires consent on the install sheet".into());
        }
        if let Some(want) = approved {
            if shared_runtime::app_approval(&r.manifest,&plan,old.as_ref())? != want {
                return Err(format!("{id}: the catalog changed since the sheet was shown; ask again"));
            }
        }
        let signer = match &pubrec {
            Some(p) => p.key.clone(),
            None => root.key(&r.signer).ok_or("signer gone from root.toml")?.pem.clone(),
        };
        let (publisher, recoveries) = match &pubrec { Some(p) => (p.id.clone(), p.recoveries), None => (r.signer.clone(), 0) };
        let source = cat.tag(&local);
        if let Some(have) = self.store().get(id)? {
            if !self.same_publisher(&have, &r, &cat, &local, &root) {
                return Err(format!("{id}: this release is from another publisher than the installed one; not installed"));
            }
        }
        // The archive: fetched by C4; for now it must be in the download folder.
        let archive = self.downloads().join(format!("{}.insula", r.archive_sha256));
        if !archive.is_file() {
            self.download_from(&r, &archive,cat.third_party())?;
        }
        let mut f = fs::File::open(&archive).map_err(|_| format!("{id}: archive not downloaded ({})", archive.display()))?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        let mut n = 0u64;
        loop {
            let k = f.read(&mut buf).map_err(|e| e.to_string())?;
            if k == 0 { break; }
            h.update(&buf[..k]);
            n += k as u64;
        }
        if n != r.archive_size || oc::hex(&h.finalize()) != r.archive_sha256 {
            let _ = fs::remove_file(&archive);
            return Err(format!("{id}: the archive is not the one the catalog names (removed)"));
        }
        let dir = self.unpack(&archive, n)?;
        let res = (|| {
            // The manifest unpacked must be the one the catalog carries.
            let got = fs::read_to_string(dir.join("atrium.toml")).map_err(|e| format!("atrium.toml: {e}"))?;
            if got != r.manifest {
                return Err(format!("{id}: the archive's manifest differs from the catalog's"));
            }
            let record = |version: &str, content: &str| Record {
                id: id.into(), version: version.into(), kind: r.kind.clone(), publisher: publisher.clone(),
                source: source.clone(), archive_sha256: r.archive_sha256.clone(),
                content: content.into(), installed_by: uid, time: now(), verified_rps: Vec::new(), recoveries,
                base: Vec::new(), arch: r.arch.clone(), manifest_sha256: oc::hex(&Sha256::digest(&r.manifest)), inventory: None, runtimes: Vec::new(),
            };
            match r.kind.as_str() {
                "font" => {
                    let (m, _) = crate::font::install(&dir, &self.fonts, std::slice::from_ref(&signer))?;
                    self.store().put(record(&m.font.version, &m.font.content))?;
                    return Ok(Response::Done { id: id.into(), version: m.font.version });
                }
                "driver" => {
                    let m = opifex_catalog::driver::DriverManifest::from_str(&r.manifest)?;
                    // Its firmware first, each from the catalog.
                    for fw in &m.driver.firmware {
                        let have = self.store().get(fw)?.map(|x| x.version);
                        let latest = local.latest(fw, portcullis_toml::layer::host_arch()).map(|x| x.version.clone());
                        if latest.is_none() {
                            return Err(format!("{id}: its firmware {fw} is not in the catalog"));
                        }
                        if have != latest {
                            self.install_catalog(fw, None, uid).map_err(|e| format!("{id}: firmware {fw}: {e}"))?;
                        }
                    }
                    let m = crate::driver::install_driver(&dir, &self.system, std::slice::from_ref(&signer))?;
                    self.store().put(record(&m.driver.version, &m.driver.content))?;
                    eprintln!("opifexd: driver {id} {}: dispensatord takes its devices from its next start", m.driver.version);
                    return Ok(Response::Done { id: id.into(), version: m.driver.version });
                }
                "firmware" => {
                    let m = crate::driver::install_firmware(&dir, &self.system, std::slice::from_ref(&signer))?;
                    self.store().put(record(&m.firmware.version, &m.firmware.content))?;
                    return Ok(Response::Done { id: id.into(), version: m.firmware.version });
                }
                "layer" => {
                    let o = crate::layer::InstallOpts { root: &self.root, keys: std::slice::from_ref(&signer),
                                                        arch: portcullis_toml::layer::host_arch(), allow_unsigned: false };
                    let (m, _) = crate::layer::install(&dir, &o)?;
                    self.store().put(record(&m.layer.version, &m.layer.content))?;
                    return Ok(Response::Done { id: id.into(), version: m.layer.version });
                }
                _ => {}
            }
            let opts = app::Opts { root: &self.root, trust: &self.trust, allow_unsigned: false,
                                   require_content: true, catalog_key: Some(&signer) };
            let (m, stage) = app::stage(&dir, &opts)?;
            if !stage.join(m.entry()).is_file() {
                let _ = fs::remove_dir_all(&stage);
                return Err(format!("{id}: entry {} missing", m.entry()));
            }
            // A catalog package ships its own libraries; the base's (rtld,
            // libc, …) always come from this machine's base, never the
            // package's (§7.5).
            let runtimes = match self.materialize(&stage,plan) {
                Ok(r) => r, Err(e) => { let _ = fs::remove_dir_all(&stage); return Err(e); }
            };
            let base = match crate::runtime::resolve(&stage.join(m.entry()), &stage, &self.sysroot, false) {
                Ok(r) => r.base,
                Err(e) => { let _ = fs::remove_dir_all(&stage); return Err(format!("{id}: {e}")); }
            };
            // WebAuthn RP ids: only those whose site names this app (§7.3).
            let verified_rps = if crate::rp::rp_ids(&r.manifest).is_empty() { Vec::new() } else {
                let mut net = fetch::Fetcher::new(self.fetch_any_cmd.clone());
                let (ok, dropped) = crate::rp::verify(&r.manifest, &publisher, id, &mut |u| net.get(u, fetch::PROOF_MAX));
                for d in dropped {
                    eprintln!("opifexd: {id}: WebAuthn RP dropped: {d}");
                }
                ok
            };
            let rec = Record {
                id: m.app.id.clone(), version: m.app.version.clone(), kind: r.kind.clone(), publisher: publisher.clone(),
                source: source.clone(), archive_sha256: r.archive_sha256.clone(),
                content: m.bundle.as_ref().and_then(|b| b.content.clone()).unwrap_or_default(),
                installed_by: owner, time: now(), verified_rps, recoveries, base,
                arch: r.arch.clone(), manifest_sha256: oc::hex(&Sha256::digest(&r.manifest)), inventory: None, runtimes,
            };
            self.finish(&stage, &m, rec, Vec::new())
        })();
        let _ = fs::remove_dir_all(&dir);
        res
    }

    // ── side-loading through the sheet (§7.4) ───────────────────────────────

    fn held(&self) -> PathBuf { self.state.join("held") }

    /// Forget previews nobody approved within [`HOLD_SECS`].
    fn prune_held(&self) {
        let Ok(rd) = fs::read_dir(self.held()) else { return };
        for e in rd.flatten() {
            let old = e.metadata().ok().and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok()).map_or(true, |age| age.as_secs() > HOLD_SECS);
            if old {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    /// Copy the file the sheet was handed, check it as a side-load, and hold
    /// it under a token for the person to approve.
    /// Who a file is installed for. The sheet names its asker; when that is
    /// an app (Files or Artifex handing over a file), the person it runs
    /// for, as the launch registry binds the uid; any other uid is the
    /// person's own. An unreadable registry or an owner with no account
    /// refuses: it never records the app as the installer.
    pub fn person_for(&self, uid: u32) -> Result<u32, String> {
        let path = self.app_registry.to_str().ok_or("the app registry's path")?;
        let reg = portcullis_peer::AppRegistry::load(path).map_err(|e| format!("the app registry: {e}"))?;
        let Some((user, _)) = reg.resolve(uid) else { return Ok(uid) };
        let name = std::ffi::CString::new(user).map_err(|_| "the app registry names no person".to_string())?;
        // SAFETY: getpwnam reads a NUL-terminated name that outlives the call;
        // the result is checked for NULL and pw_uid copied out before any
        // other getpw* call can reuse the static entry.
        let pw = unsafe { libc::getpwnam(name.as_ptr()) };
        if pw.is_null() {
            return Err(format!("{user}, whose app asked, has no account"));
        }
        // SAFETY: pw is non-NULL, from getpwnam just above.
        Ok(unsafe { (*pw).pw_uid })
    }

    fn preview_local(&self, file: std::os::fd::OwnedFd, for_uid: u32) -> Result<Response, String> {
        use std::io::Read;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let for_uid = self.person_for(for_uid)?;
        self.prune_held();
        let held = self.held();
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&held).map_err(|e| format!("{}: {e}", held.display()))?;
        let mut t = [0u8; 16];
        fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut t)).map_err(|e| format!("/dev/urandom: {e}"))?;
        let token = oc::hex(&t);
        let path = held.join(format!("{token}.insula"));
        let mut dst = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let n = std::io::copy(&mut fs::File::from(file).take(LOCAL_MAX + 1), &mut dst);
        let res = (|| {
            let n = n.map_err(|e| format!("reading the file: {e}"))?;
            if n > LOCAL_MAX {
                return Err(format!("larger than {} GB", LOCAL_MAX >> 30));
            }
            let dir = self.unpack(&path, n)?;
            let app = self.describe_local(&dir, n, for_uid);
            let _ = fs::remove_dir_all(&dir);
            let app = app?;
            fs::write(held.join(format!("{token}.toml")), format!("{}\n{for_uid}\n", app.manifest_sha256))
                .map_err(|e| e.to_string())?;
            Ok(Response::LocalPreview { token: token.clone(), app })
        })();
        if res.is_err() {
            let _ = fs::remove_file(&path);
        }
        res
    }

    /// What the sheet shows for an unpacked side-load: an app signed by a
    /// key on the side-load list, and not one a catalog keeps up to date.
    fn describe_local(&self, dir: &Path, size: u64, uid: u32) -> Result<Described, String> {
        let text = fs::read_to_string(dir.join("atrium.toml")).map_err(|_| "not an app bundle (no atrium.toml)".to_string())?;
        let v: toml::Value = text.parse().map_err(|e| format!("atrium.toml: {e}"))?;
        let a = v.get("app").ok_or("only apps install from a file")?;
        let s = |k: &str| a.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let id = s("id");
        let publisher = match self.trust.verify_publisher(dir, &text, portcullis_trust::Demand::PolicyDefault) {
            Ok(Some(h)) => oc::hex(&h),
            Ok(None) => return Err(format!("{id}: not signed; a file installs only when signed by a publisher this machine trusts")),
            Err(e) => return Err(format!("{id}: {e}")),
        };
        let rec = self.store().get(&id)?;
        if let Some(r) = rec.as_ref().filter(|r| r.source != "side-load") {
            return Err(format!("{id} is installed from {}; it updates from there", r.source));
        }
        let plain = |c: String| c.split('=').next().unwrap_or("").to_string();
        let added = match &rec {
            Some(_) => {
                let have = fs::read_to_string(self.root.join("apps").join(&id).join("atrium.toml")).unwrap_or_default();
                updates::decide(&have, &text, true, None).1.into_iter().map(plain).collect()
            }
            None => Vec::new(),
        };
        let (_,plan) = self.app_plan(&text,uid,rec.as_ref())?;
        if rec.as_ref().is_some_and(|r| (!r.runtimes.is_empty() || !plan.is_empty()) && r.publisher != publisher) {
            return Err("this file is from a different publisher".into());
        }
        let runtime_recovery = shared_runtime::changes(&plan,rec.as_ref().map_or(&[],|r| &r.runtimes)).1;
        Ok(Described {
            id: id.clone(), kind: "app".into(), name: s("name"), description: s("description"), latest: s("version"),
            publisher, capabilities: updates::caps(&text).into_iter().map(plain).collect(), archive_size: size,
            installed: rec.as_ref().map(|x| x.version.clone()), manifest_sha256: shared_runtime::app_approval(&text,&plan,rec.as_ref())?, added,
            runtime_updates: shared_runtime::summary(&plan),
            recovered: runtime_recovery, local: true, ..Default::default()
        })
    }

    fn install_held(&self, token: &str, manifest_sha256: &str, for_uid: u32) -> Result<Response, String> {
        if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("not a token".into());
        }
        let for_uid = self.person_for(for_uid)?;
        self.prune_held();
        let (path, meta) = (self.held().join(format!("{token}.insula")), self.held().join(format!("{token}.toml")));
        let held = fs::read_to_string(&meta).map_err(|_| "that file is no longer held; open it again".to_string())?;
        let _ = fs::remove_file(&meta);
        let res = (|| {
            let mut l = held.lines();
            if l.next() != Some(manifest_sha256) || l.next() != Some(for_uid.to_string().as_str()) {
                return Err("not the file the sheet showed".to_string());
            }
            self.install_local(&path, for_uid, Some(manifest_sha256))
        })();
        let _ = fs::remove_file(&path);
        res
    }

    fn install_local(&self, path: &Path, uid: u32, expect: Option<&str>) -> Result<Response, String> {
        let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let (dir, temp) = if meta.is_file() {
            (self.unpack(path, meta.len())?, true)
        } else {
            (path.to_path_buf(), false)
        };
        let res = (|| {
            let opts = app::Opts { root: &self.root, trust: &self.trust, allow_unsigned: false,
                                   require_content: self.require_content, catalog_key: None };
            let (m, stage) = app::stage(&dir, &opts)?;
            let entry = stage.join(m.entry());
            if !entry.is_file() {
                let _ = fs::remove_dir_all(&stage);
                return Err(format!("entry {} missing", m.entry()));
            }
            let prepared = (|| {
                let text = fs::read_to_string(stage.join("atrium.toml")).map_err(|e| e.to_string())?;
                let publisher = self.trust.verify_publisher(&stage,&text,portcullis_trust::Demand::PolicyDefault)?
                    .map(|h| oc::hex(&h)).unwrap_or_default();
                let previous = self.store().get(&m.app.id)?;
                if let Some(r) = previous.as_ref().filter(|r| !r.runtimes.is_empty() || !m.shared_runtimes.is_empty()) {
                    if r.source != "side-load" || r.publisher != publisher || (uid != 0 && uid != r.installed_by) {
                        return Err("this side-load cannot replace the installed publisher or runtime owner".into());
                    }
                }
                let (owner,plan) = self.app_plan(&text,uid,previous.as_ref())?;
                if !plan.is_empty() && (expect.is_none() || publisher.is_empty() || m.bundle.as_ref().and_then(|b| b.content.as_ref()).is_none()) {
                    return Err("a shared runtime requires a packed, signed bundle and install sheet approval".into());
                }
                let approval = shared_runtime::app_approval(&text,&plan,previous.as_ref())?;
                if expect.is_some_and(|s| s != approval) { return Err("not the file the sheet showed".into()); }
                let runtimes = self.materialize(&stage,plan)?;
                let runtime = crate::runtime::resolve(&entry,&stage,&self.sysroot,runtimes.is_empty())?;
                Ok((text,publisher,owner,runtimes,runtime))
            })();
            let (text,publisher,owner,runtimes,runtime) = match prepared {
                Ok(p) => p, Err(e) => { let _ = fs::remove_dir_all(&stage); return Err(e); }
            };
            let rec = Record {
                id: m.app.id.clone(), version: m.app.version.clone(), kind: "app".into(), publisher,
                source: "side-load".into(), archive_sha256: String::new(),
                content: m.bundle.as_ref().and_then(|b| b.content.clone()).unwrap_or_default(),
                installed_by: owner, time: now(), verified_rps: Vec::new(), recoveries: 0, base: runtime.base,
                arch: portcullis_toml::layer::host_arch().into(), manifest_sha256: oc::hex(&Sha256::digest(&text)), inventory: None, runtimes,
            };
            self.finish(&stage, &m, rec, runtime.local_files)
        })();
        if temp {
            let _ = fs::remove_dir_all(&dir);
        }
        res
    }

    fn uninstall(&self, id: &str) -> Result<Response, String> {
        if !portcullis_toml::validate::is_valid_app_id(id) { return Err("invalid app id".into()); }
        let _activation = portcullis_mounts::revision_lock(&self.root, true).map_err(|e| e.to_string())?;
        match self.store().get(id)? {
            Some(r) if r.kind == "font" => crate::font::remove(&self.fonts, id)?,
            // Older versions a workspace still names stay; this one goes,
            // unless a running workspace has it mounted.
            Some(r) if r.kind == "layer" => { crate::layer::remove(&self.root, &format!("{id}@{}", r.version))?; }
            Some(r) if r.kind == "driver" => crate::driver::remove_driver(&self.system, id)?,
            Some(r) if r.kind == "firmware" => {
                // Its folder is the one whose manifest names it.
                for base in [crate::driver::FIRMWARE_JAILED, crate::driver::FIRMWARE_KERNEL] {
                    for e in fs::read_dir(self.system.join(base)).into_iter().flatten().flatten() {
                        if let Ok(t) = fs::read_to_string(e.path().join("atrium.toml")) {
                            if opifex_catalog::driver::FirmwareManifest::from_str(&t).is_ok_and(|m| m.firmware.id == id) {
                                crate::driver::remove_firmware(&self.system, &t)?;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let rec = self.store().remove(id)?;
        let mut gone = false;
        for p in [self.root.join("apps").join(id), app::state(&self.root).join("prev").join(id)] {
            if fs::symlink_metadata(&p).is_ok() {
                crate::revision::retire(&self.root, &p, id)?;
                gone = true;
            }
        }
        crate::revision::collect(&self.root, &self.state, id)?;
        if rec.is_none() && !gone {
            return Err(format!("{id} is not installed"));
        }
        Ok(Response::Done { id: id.into(), version: rec.map(|r| r.version).unwrap_or_default() })
    }

    fn rollback(&self, id: &str, approved: Option<(&str, &str)>) -> Result<Response, String> {
        let active = self.store().get(id)?.ok_or("app is not installed")?;
        if active.kind != "app" { return Err(format!("{id}: only apps keep the version before")); }
        let prev = app::state(&self.root).join("prev").join(id);
        let m = fs::read_to_string(prev.join("atrium.toml")).map_err(|e| format!("{id}: previous manifest: {e}"))?;
        let manifest = portcullis_toml::Manifest::from_str(&m).map_err(|e| format!("{e:?}"))?;
        let mut rec = match crate::revision::at(&prev, &self.state)? {
            Some(r) if r.id == id => r,
            Some(_) => return Err("previous revision belongs to another app".into()),
            None => return Err("previous tree predates revision records; reinstall that signed release".into()),
        };
        self.verify_rollback_runtimes(&prev, &rec)?;
        let current = crate::revision::key(&active)?;
        let new = app::state(&self.root).join("staging").join(format!("{id}.rollback"));
        if new.try_exists().map_err(|e| e.to_string())? { fs::remove_dir_all(&new).map_err(|e| e.to_string())?; }
        let r = crate::runtime::rebase(&prev, &new, manifest.entry(), &self.sysroot, rec.source == "side-load" && rec.runtimes.is_empty())?;
        rec.base = r.base;
        let target = crate::revision::key(&rec)?;
        let have = fs::read_to_string(self.root.join("apps").join(id).join("atrium.toml")).map_err(|e| e.to_string())?;
        let mut warnings = self.rollback_risks(&rec)?;
        warnings.extend(updates::decide(&have, &m, true, None).1);
        if rec.publisher != active.publisher { warnings.push("signing publisher changes".into()); }
        if let Some(pair) = approved {
            if pair != (current.as_str(), target.as_str()) {
                fs::remove_dir_all(&new).map_err(|e| e.to_string())?;
                return Err("rollback target changed".into());
            }
        } else if !warnings.is_empty() {
            fs::remove_dir_all(&new).map_err(|e| e.to_string())?;
            return Err(format!("Rollback requires confirmation: {}. To approve this revision: opifex rollback {id} --confirm {current} {target}", warnings.join(", ")));
        }
        crate::revision::activate(&self.root, &self.state, &new, &rec, &manifest, &self.trust, true)?;
        Ok(Response::Done { id: id.into(), version: rec.version })
    }
}

fn find_signed_rootfs_manifest(
    bundle_dir: &Path,
    manifest: &oc::boot::BootManifest,
) -> Result<(Vec<u8>, oc::Hash), String> {
    let bf = manifest
        .files
        .iter()
        .find(|f| {
            f.path == "/boot/kernel/rootfs.manifest"
                || f.path == "/rootfs.manifest"
                || (f.path.starts_with("/boot/")
                    && f.path.ends_with("/rootfs.manifest")
                    && f.path.matches('/').count() == 3)
        })
        .ok_or("boot.manifest lacks rootfs.manifest entry required for --rootfs-cas-url")?;

    let full_rel = bf.path.trim_start_matches('/');
    let mut rels: Vec<&str> = vec![full_rel];
    if let Some(after_boot) = bf.path.strip_prefix("/boot/") {
        rels.push(after_boot);
        if let Some((_, leaf)) = after_boot.split_once('/') {
            rels.push(leaf);
        }
    }

    for rel in rels {
        if let Ok(file) = oc::cas::open_rel_regular_file_nofollow(bundle_dir, rel) {
            let max = oc::boot::MAX_ROOTFS_MANIFEST_BYTES as u64;
            let mut bytes = Vec::new();
            file.take(max + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("rootfs.manifest: {e}"))?;
            if !bytes.is_empty() && bytes.len() <= oc::boot::MAX_ROOTFS_MANIFEST_BYTES {
                return Ok((bytes, bf.sha256));
            }
        }
    }
    Err("stage-os: rootfs.manifest missing from bundle_dir".into())
}

fn detect_active_slot_dev<'a>(slot_a: &'a str, slot_b: &'a str) -> Option<&'a str> {
    #[cfg(target_os = "freebsd")]
    {
        if let Ok(out) = Command::new("/sbin/kenv")
            .args(["-q", "vfs.root.mountfrom"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let dev_part = s
                    .split_once(':')
                    .map(|(_, rest)| rest.split(':').next().unwrap_or(rest))
                    .unwrap_or("");
                if dev_part == slot_b {
                    return Some(slot_b);
                }
                if dev_part == slot_a {
                    return Some(slot_a);
                }
            }
        }
        if let Ok(out) = Command::new("/sbin/sysctl")
            .args(["-n", "kern.bootfile"])
            .output()
        {
            if out.status.success() {
                let bf = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if bf.contains("/kernel.B/") {
                    return Some(slot_b);
                }
                if bf.contains("/kernel.A/") {
                    return Some(slot_a);
                }
            }
        }
    }
    let _ = (slot_a, slot_b);
    None
}

fn create_unique_0700_dir(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Ok(sm) = fs::symlink_metadata(parent) {
        if !sm.file_type().is_dir() {
            return Err(format!("{}: not a non-symlink directory", parent.display()));
        }
    } else {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| e.to_string())?;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    for _ in 0..16 {
        let seq = STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cand = parent.join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&cand) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(format!("failed to create unique staging directory under {}", parent.display()))
}

fn prefetch_cas_chunks_to_store(
    net: &mut fetch::Fetcher,
    cas_base: &str,
    encoding: oc::cas::ChunkEncoding,
    refs: &[oc::cas::CasChunkRef],
    store_dir: &Path,
) -> Result<(u64, u64), String> {
    let mut fetched = 0u64;
    let mut wire_bytes = 0u64;
    let mut idx = 0usize;
    while idx < refs.len() {
        let mut batch_refs = Vec::with_capacity(fetch::CAS_FETCH_BATCH);
        let mut reqs = Vec::with_capacity(fetch::CAS_FETCH_BATCH);
        let mut batch_max_sum = 0u64;
        while idx < refs.len() && batch_refs.len() < fetch::CAS_FETCH_BATCH {
            let ch = &refs[idx];
            let max_wire = oc::cas::CasIndex::max_wire_bytes(ch.size, encoding);
            if !batch_refs.is_empty()
                && batch_max_sum.saturating_add(max_wire) > fetch::MAX_BATCH_TOTAL_BYTES
            {
                break;
            }
            batch_max_sum = batch_max_sum.saturating_add(max_wire);
            let rel = oc::cas::CasIndex::chunk_rel_path(&ch.sha256, encoding);
            let url = fetch::join(cas_base, &rel);
            batch_refs.push((ch, rel));
            reqs.push((url, max_wire));
            idx += 1;
        }
        let replies = net.get_batch(&reqs)?;
        if replies.len() != batch_refs.len() {
            return Err("fetcher returned wrong batch reply count".into());
        }
        for ((ch, rel), reply) in batch_refs.into_iter().zip(replies) {
            let wire = reply?;
            oc::cas::decode_and_verify_chunk(&wire, ch.size, &ch.sha256, encoding)?;
            oc::cas::write_blob_atomic(&store_dir.join(rel), &wire, 0o600)?;
            fetched = fetched.saturating_add(1);
            wire_bytes = wire_bytes.saturating_add(wire.len() as u64);
        }
    }
    Ok((fetched, wire_bytes))
}

