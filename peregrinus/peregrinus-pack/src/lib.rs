//! Packager for `org.atrium.runtime.peregrinus` Opifex shared runtimes and
//! Peregrinus `.insula` application bundles.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use opifex_catalog::runtime::{Package as RuntimePackage, Runtime as RuntimeInfo};
use peregrinus_manifest::{validate_rel_path, IsolationMode, Mode, PeregrinusManifest, Target};
use portcullis_toml::validate::is_valid_app_id;
use serde::Serialize;
use thiserror::Error;

/// Canonical Opifex runtime ID for Peregrinus.
pub const RUNTIME_ID: &str = "org.atrium.runtime.peregrinus";
/// Canonical Opifex shared-library SONAME shipped by `org.atrium.runtime.peregrinus`.
pub const RUNTIME_SONAME: &str = "libperegrinus.so.1";
/// Canonical project identifier for advisories.
pub const RUNTIME_PROJECT: &str = "org.atrium:peregrinus";
/// Default ABI tag.
pub const DEFAULT_RUNTIME_ABI: &str = "peregrinus-1";
/// Default runtime version.
pub const DEFAULT_RUNTIME_VERSION: &str = "0.1.0";

#[derive(Debug, Error)]
pub enum PackError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("opifex error: {0}")]
    Opifex(String),
    #[error("manifest error: {0}")]
    Manifest(String),
}

/// Configuration for building an `org.atrium.runtime.peregrinus` runtime directory.
#[derive(Debug, Clone)]
pub struct RuntimePackSpec {
    pub version: String,
    pub abi: String,
    pub arch: String,
    pub lib_path: PathBuf,
    pub out_dir: PathBuf,
    pub archive_out: Option<PathBuf>,
    pub signing_key_pem: Option<String>,
}

/// Configuration for building a Peregrinus `.insula` app bundle directory.
#[derive(Debug, Clone)]
pub struct AppPackSpec {
    pub app_id: String,
    pub app_name: String,
    pub app_version: String,
    pub target: Target,
    pub mode: Mode,
    pub isolation: IsolationMode,
    pub entrypoint: String,
    pub launch_bin: PathBuf,
    pub worker_bin: Option<PathBuf>,
    pub guest_source: Option<PathBuf>,
    pub guest_image: Option<String>,
    pub runtime_abi: String,
    pub out_dir: PathBuf,
    pub archive_out: Option<PathBuf>,
    pub signing_key_pem: Option<String>,
}

#[derive(Serialize)]
struct RuntimeTemplate<'a> {
    kind: &'a str,
    runtime: RuntimeTemplateInner<'a>,
}

#[derive(Serialize)]
struct RuntimeTemplateInner<'a> {
    id: &'a str,
    version: &'a str,
    abi: &'a str,
    arch: &'a str,
    project: &'a str,
    libraries: [&'a str; 1],
}

/// Build and verify an Opifex `kind = "runtime"` tree for `org.atrium.runtime.peregrinus`.
///
/// Validates `libperegrinus.so.1` against `opifex_catalog::runtime::Package` and
/// `opifex::shared_runtime::pack` (ELF64, matching arch, `DT_SONAME == "libperegrinus.so.1"`,
/// no `PT_INTERP`, size `<= 32 MiB`), and optionally writes an `.insula` archive.
/// Maximum byte length of an app version token emitted into `atrium.toml`.
pub(crate) const MAX_VERSION_LEN: usize = 64;
/// Maximum byte length of a human-readable app name emitted into `atrium.toml`.
pub(crate) const MAX_APP_NAME_LEN: usize = 128;

pub(crate) fn valid_runtime_arch_bytes(b: &[u8]) -> bool {
    b == b"aarch64" || b == b"amd64"
}

pub(crate) fn valid_app_name_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_APP_NAME_LEN {
        return false;
    }
    let mut has_non_ws = false;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if c < 0x20 || c == 0x7f || c == b'"' || c == b'\\' {
            return false;
        }
        if !matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
            has_non_ws = true;
        }
        i += 1;
    }
    has_non_ws
}

pub(crate) fn valid_app_version_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > MAX_VERSION_LEN {
        return false;
    }
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if !(c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+')) {
            return false;
        }
        i += 1;
    }
    true
}

pub(crate) fn sanitize_guest_file_mode(mode: u32) -> u32 {
    mode & 0o755
}

pub fn pack_runtime(spec: &RuntimePackSpec) -> Result<RuntimeInfo, PackError> {
    if !valid_runtime_arch_bytes(spec.arch.as_bytes()) {
        return Err(PackError::Manifest(format!(
            "unsupported runtime arch {:?} (expected aarch64 or amd64)",
            spec.arch
        )));
    }
    if !spec.lib_path.is_file() {
        return Err(PackError::Manifest(format!(
            "runtime library {} does not exist or is not a regular file",
            spec.lib_path.display()
        )));
    }
    if spec.out_dir.exists() {
        fs::remove_dir_all(&spec.out_dir)?;
    }
    fs::create_dir_all(&spec.out_dir)?;
    let dst_lib = spec.out_dir.join(RUNTIME_SONAME);
    fs::copy(&spec.lib_path, &dst_lib)?;
    fs::set_permissions(&dst_lib, fs::Permissions::from_mode(0o644))?;

    let tpl = RuntimeTemplate {
        kind: "runtime",
        runtime: RuntimeTemplateInner {
            id: RUNTIME_ID,
            version: &spec.version,
            abi: &spec.abi,
            arch: &spec.arch,
            project: RUNTIME_PROJECT,
            libraries: [RUNTIME_SONAME],
        },
    };
    let manifest_text = toml::to_string(&tpl)
        .map_err(|e| PackError::Manifest(format!("render runtime manifest: {e}")))?;

    let info = opifex::shared_runtime::pack(
        &spec.out_dir,
        &manifest_text,
        spec.signing_key_pem.as_deref(),
    )
    .map_err(PackError::Opifex)?;

    // Double-check the emitted atrium.toml passes opifex_catalog::runtime::Package::parse.
    let written = fs::read_to_string(spec.out_dir.join("atrium.toml"))?;
    RuntimePackage::parse(&written).map_err(PackError::Opifex)?;

    if let Some(ref archive_path) = spec.archive_out {
        let bytes = opifex::archive::pack(&spec.out_dir).map_err(PackError::Opifex)?;
        if let Some(parent) = archive_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(archive_path, bytes)?;
    }
    Ok(info)
}

/// How the bundle's `bin/launch` gets the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeLink {
    /// `bin/launch` loads `libperegrinus.so.1` from the shared runtime bundle.
    Shared,
    /// As `Shared`, for a host whose engine runs the program natively (x86-64): the app asks
    /// for the `windows` system call class, with which the engine traps the program's own
    /// system calls (peregrinus.md §10.11). Windows targets only.
    SharedNative,
}

/// Where Atrium's font library is, in the host and (with the `fonts` capability) in the jail
/// (fonts.md §2). The engine looks for fonts under `/usr/share/fonts`.
pub const SYSTEM_FONTS_DIR: &str = "/usr/share/fonts/atrium";

/// What a bundle's manifest asks for beyond the least every Peregrinus app gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extras {
    pub link: RuntimeLink,
    /// Read Atrium's font library. A program that draws text needs it: an app jail has no
    /// fonts of its own, and the engine carries none.
    pub system_fonts: bool,
    /// The program starts other programs (CreateProcess): the `windows-spawn` class instead
    /// of `windows`, which the person is asked about and which a jail gets only with a
    /// memory limit. The value is that limit in MiB, written as `[resources] memory`
    /// (peregrinus.md §10.14). Native lane only.
    pub start_programs_mb: Option<u32>,
    /// The `network` capability the manifest asks for (the person is asked as for any app).
    pub network: Network,
    /// The program's menu goes in Forum's bar (`status-item`, peregrinus.md §12.5); without
    /// it the menu stays in its window.
    pub bar_menu: bool,
}

/// A bundle's `network` capability (portcullis.md): none, the jail's own loopback, or out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    #[default]
    None,
    Loopback,
    Full,
}

impl Default for Extras {
    fn default() -> Self {
        Extras { link: RuntimeLink::Shared, system_fonts: false, start_programs_mb: None, network: Network::None, bar_menu: false }
    }
}

/// Render least-privilege `atrium.toml` text delegating `org.atrium.runtime.peregrinus`.
///
/// - CLI mode requests only `syscalls = "app"` (no graphics, no network, no audio, no files).
/// - GUI mode adds `graphics = "fresco"` (no network, no audio, no files).
pub fn render_app_atrium_toml(spec: &AppPackSpec) -> Result<String, PackError> {
    render_app_atrium_toml_with(spec, &Extras::default())
}

/// [`render_app_atrium_toml`] with what else the bundle asks for.
pub fn render_app_atrium_toml_with(spec: &AppPackSpec, extras: &Extras) -> Result<String, PackError> {
    let link = extras.link;
    if extras.system_fonts && spec.mode != Mode::Gui {
        return Err(PackError::Manifest("system fonts are for gui bundles only".into()));
    }
    if link == RuntimeLink::SharedNative && spec.target != Target::WindowsX86_64 {
        return Err(PackError::Manifest("the native lane is for windows-x86_64 bundles only".into()));
    }
    if extras.start_programs_mb.is_some() && link != RuntimeLink::SharedNative {
        return Err(PackError::Manifest("starting other programs is for the native lane only".into()));
    }
    if extras.start_programs_mb == Some(0) {
        return Err(PackError::Manifest("the memory limit of an app that starts programs must be above 0".into()));
    }
    if !is_valid_app_id(&spec.app_id) || spec.app_id.len() > 128 {
        return Err(PackError::Manifest(format!(
            "invalid app_id {:?}",
            spec.app_id
        )));
    }
    if !valid_app_name_bytes(spec.app_name.as_bytes())
        || spec.app_name.trim().is_empty()
        || spec.app_name.chars().any(|c| c.is_control())
    {
        return Err(PackError::Manifest("invalid app_name".into()));
    }
    if !valid_app_version_bytes(spec.app_version.as_bytes()) {
        return Err(PackError::Manifest("invalid app_version".into()));
    }
    if !portcullis_toml::validate::runtime_token(&spec.runtime_abi) {
        return Err(PackError::Manifest("invalid runtime_abi token".into()));
    }

    let graphics_line = match spec.mode {
        Mode::Gui => "graphics = \"fresco\"\n",
        Mode::Cli => "",
    };
    let worker_section = match spec.isolation {
        IsolationMode::InProcess => "",
        IsolationMode::Worker => {
            "\n\
             [[workers]]\n\
             name = \"vaahana-worker\"\n\
             entry = \"bin/vaahana-worker\"\n\
             input = \"message\"\n\
             lifetime = \"session\"\n\
             memory = \"512M\"\n\
             isolation = \"jail\"\n"
        }
    };
    let (class, runtime_section) = match link {
        RuntimeLink::Shared | RuntimeLink::SharedNative => (
            match (link, extras.start_programs_mb) {
                (RuntimeLink::Shared, _) => "app",
                (RuntimeLink::SharedNative, None) => "windows",
                (RuntimeLink::SharedNative, Some(_)) => "windows-spawn",
            },
            format!(
            "\n[[shared-runtime]]\nid = \"{RUNTIME_ID}\"\ncatalog = \"atrium\"\npublisher = \"platform\"\nabi = \"{}\"\n",
            spec.runtime_abi)),
    };
    let fonts_section = if extras.system_fonts {
        format!("\n[capabilities.fonts]\nmode = \"read-only\"\npaths = [\"{SYSTEM_FONTS_DIR}\"]\n")
    } else {
        String::new()
    };
    let bar_line = if extras.bar_menu { "status-item = true\n" } else { "" };
    let network_line = match extras.network {
        Network::None => "",
        Network::Loopback => "network = \"loopback\"\n",
        Network::Full => "network = \"full\"\n",
    };
    let resources_section = match extras.start_programs_mb {
        Some(mb) => format!("\n[resources]\nmemory = \"{mb}M\"\n"),
        None => String::new(),
    };
    let toml_text = format!(
        "[app]\n\
         id = \"{id}\"\n\
         name = \"{name}\"\n\
         version = \"{ver}\"\n\
         entry = \"bin/launch\"\n\
         \n\
         [capabilities]\n\
         syscalls = \"{class}\"\n\
         {network_line}\
         {graphics_line}\
         {bar_line}\
         {fonts_section}\
         {resources_section}\
         {runtime_section}\
         {worker_section}",
        id = spec.app_id,
        name = spec.app_name,
        ver = spec.app_version,
    );

    let parsed = portcullis_toml::Manifest::from_str(&toml_text)
        .map_err(|e| PackError::Manifest(format!("generated atrium.toml invalid: {e}")))?;
    let report = portcullis_toml::validate(&parsed);
    if !report.is_ok() {
        return Err(PackError::Manifest(format!(
            "generated atrium.toml failed validation: {}",
            report.errors.join("; ")
        )));
    }
    Ok(toml_text)
}

/// Render and validate `peregrinus.toml` for the app bundle.
pub fn render_peregrinus_toml(spec: &AppPackSpec) -> Result<String, PackError> {
    render_peregrinus_toml_with_args(spec, &[])
}

/// [`render_peregrinus_toml`] with arguments the entry program is always started with
/// (before any the launch adds).
pub fn render_peregrinus_toml_with_args(spec: &AppPackSpec, args: &[String]) -> Result<String, PackError> {
    validate_rel_path("entrypoint", &spec.entrypoint)
        .map_err(|e| PackError::Manifest(e.to_string()))?;
    if spec.guest_image.is_none() && !spec.entrypoint.starts_with("guest/") {
        return Err(PackError::Manifest(
            "entrypoint must live under guest/ when guest_image is unset".into(),
        ));
    }
    if let Some(ref img) = spec.guest_image {
        validate_rel_path("guest_image", img).map_err(|e| PackError::Manifest(e.to_string()))?;
        if !img.starts_with("guest/") {
            return Err(PackError::Manifest(
                "guest_image must live under guest/".into(),
            ));
        }
    }

    let manifest = PeregrinusManifest {
        schema: peregrinus_manifest::SCHEMA_VERSION,
        target: spec.target,
        mode: spec.mode,
        isolation: spec.isolation,
        appearance: Default::default(),
        entrypoint: spec.entrypoint.clone(),
        guest_image: spec.guest_image.clone(),
        args: args.to_vec(),
        limits: Default::default(),
        display: Default::default(),
    };
    manifest
        .validate()
        .map_err(|e| PackError::Manifest(e.to_string()))?;
    let text =
        toml::to_string(&manifest).map_err(|e| PackError::Manifest(format!("render TOML: {e}")))?;
    // Re-parse with strict deny_unknown_fields parser as positive verification.
    PeregrinusManifest::parse(&text).map_err(|e| PackError::Manifest(e.to_string()))?;
    Ok(text)
}

/// Build and verify a Peregrinus `.insula` app bundle directory (`atrium.toml`,
/// `peregrinus.toml`, `bin/launch`, `guest/`, `content.index`, optional `atrium.sig`,
/// optional `.insula` archive).
pub fn pack_app(spec: &AppPackSpec) -> Result<portcullis_toml::Manifest, PackError> {
    pack_app_with(spec, &Extras::default())
}

/// [`pack_app`] for either way of getting the engine.
pub fn pack_app_with(spec: &AppPackSpec, extras: &Extras) -> Result<portcullis_toml::Manifest, PackError> {
    pack_app_with_args(spec, extras, &[])
}

/// [`pack_app_with`], and the entry program's fixed arguments (`peregrinus.toml` `args`).
pub fn pack_app_with_args(
    spec: &AppPackSpec,
    extras: &Extras,
    args: &[String],
) -> Result<portcullis_toml::Manifest, PackError> {
    if !spec.launch_bin.is_file() {
        return Err(PackError::Manifest(format!(
            "launch binary {} does not exist",
            spec.launch_bin.display()
        )));
    }
    if spec.isolation == IsolationMode::Worker {
        let Some(ref worker_bin) = spec.worker_bin else {
            return Err(PackError::Manifest(
                "worker_bin is required when isolation = \"worker\"".into(),
            ));
        };
        if !worker_bin.is_file() {
            return Err(PackError::Manifest(format!(
                "worker binary {} does not exist or is not a regular file",
                worker_bin.display()
            )));
        }
    }
    let atrium_toml = render_app_atrium_toml_with(spec, extras)?;
    let peregrinus_toml = render_peregrinus_toml_with_args(spec, args)?;

    if spec.out_dir.exists() {
        fs::remove_dir_all(&spec.out_dir)?;
    }
    fs::create_dir_all(spec.out_dir.join("bin"))?;
    fs::create_dir_all(spec.out_dir.join("guest"))?;

    let dst_launch = spec.out_dir.join("bin/launch");
    fs::copy(&spec.launch_bin, &dst_launch)?;
    fs::set_permissions(&dst_launch, fs::Permissions::from_mode(0o755))?;

    if spec.isolation == IsolationMode::Worker {
        if let Some(ref worker_bin) = spec.worker_bin {
            let dst_worker = spec.out_dir.join("bin/vaahana-worker");
            fs::copy(worker_bin, &dst_worker)?;
            fs::set_permissions(&dst_worker, fs::Permissions::from_mode(0o755))?;
        }
    }

    let src_meta = spec
        .guest_source
        .as_ref()
        .map(fs::symlink_metadata)
        .transpose()
        .map_err(|e| {
            PackError::Manifest(format!(
                "guest source {}: {e}",
                spec.guest_source
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ))
        })?;
    if let (Some(src), Some(meta)) = (&spec.guest_source, &src_meta) {
        if meta.file_type().is_symlink() {
            return Err(PackError::Manifest(format!(
                "symlinks are not permitted in guest payload: {}",
                src.display()
            )));
        }
    }

    match (&spec.guest_source, &src_meta, &spec.guest_image) {
        (Some(src), Some(meta), _) if meta.file_type().is_dir() => {
            copy_dir_no_symlinks(src, &spec.out_dir.join("guest"))?;
            if let Some(ref img) = spec.guest_image {
                if !spec.out_dir.join(img).is_file() {
                    return Err(PackError::Manifest(format!(
                        "guest_image {img:?} missing after copying guest directory {}",
                        src.display()
                    )));
                }
            }
        }
        (Some(src), Some(meta), Some(img)) if meta.file_type().is_file() => {
            let src_cstr = path_to_cstr(src.as_os_str())?;
            let mut src_file = open_regular_nofollow(None, &src_cstr)?;
            let target = spec.out_dir.join(img);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            copy_regular_file(&mut src_file, 0o644, &target)?;
        }
        (Some(src), Some(meta), None) if meta.file_type().is_file() => {
            let src_cstr = path_to_cstr(src.as_os_str())?;
            let mut src_file = open_regular_nofollow(None, &src_cstr)?;
            let mode = src_file.metadata()?.mode();
            let target = spec.out_dir.join(&spec.entrypoint);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            copy_regular_file(&mut src_file, mode, &target)?;
        }
        (Some(src), _, _) => {
            return Err(PackError::Manifest(format!(
                "guest source {} is not a regular file or directory",
                src.display()
            )));
        }
        (None, _, Some(img)) => {
            let target = spec.out_dir.join(img);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, b"PEREGRINUS-MOCK-GUEST-PAYLOAD\n")?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        }
        (None, _, None) => {
            // Sample placeholder payload so the bundle passes content indexing cleanly.
            let target = spec.out_dir.join(&spec.entrypoint);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(target, b"PEREGRINUS-MOCK-GUEST-PAYLOAD\n")?;
        }
    }

    fs::write(spec.out_dir.join("atrium.toml"), atrium_toml)?;
    fs::write(spec.out_dir.join("peregrinus.toml"), peregrinus_toml)?;

    let packed = opifex::app::pack(&spec.out_dir, spec.signing_key_pem.as_deref())
        .map_err(PackError::Opifex)?;

    if let Some(ref archive_path) = spec.archive_out {
        let bytes = opifex::archive::pack(&spec.out_dir).map_err(PackError::Opifex)?;
        if let Some(parent) = archive_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(archive_path, bytes)?;
    }
    Ok(packed)
}

fn path_to_cstr(os: &std::ffi::OsStr) -> Result<CString, PackError> {
    CString::new(os.as_bytes())
        .map_err(|_| PackError::Manifest("NUL byte in guest payload path".into()))
}

fn open_dir_nofollow(dirfd: Option<RawFd>, name: &CStr) -> Result<OwnedFd, PackError> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is a valid NUL-terminated C string; `dirfd` (when `Some`) is an open
    // directory descriptor owned by the caller.
    let fd = unsafe {
        match dirfd {
            Some(dfd) => libc::openat(dfd, name.as_ptr(), flags),
            None => libc::open(name.as_ptr(), flags),
        }
    };
    if fd < 0 {
        return Err(PackError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `fd` was just returned open and non-negative from `open`/`openat`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_regular_nofollow(dirfd: Option<RawFd>, name: &CStr) -> Result<File, PackError> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `name` is a valid NUL-terminated C string; `dirfd` (when `Some`) is an open
    // directory descriptor owned by the caller.
    let fd = unsafe {
        match dirfd {
            Some(dfd) => libc::openat(dfd, name.as_ptr(), flags),
            None => libc::open(name.as_ptr(), flags),
        }
    };
    if fd < 0 {
        return Err(PackError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `fd` was just returned open and non-negative from `open`/`openat`.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(PackError::Manifest(
            "non-regular entry is not permitted in guest payload".into(),
        ));
    }
    if meta.nlink() != 1 {
        return Err(PackError::Manifest(
            "hardlinked files are not permitted in guest payload".into(),
        ));
    }
    Ok(file)
}

fn copy_regular_file(src_file: &mut File, src_mode: u32, dst: &Path) -> Result<(), PackError> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(dst)?;
    io::copy(src_file, &mut out)?;
    out.flush()?;
    drop(out);
    fs::set_permissions(
        dst,
        fs::Permissions::from_mode(sanitize_guest_file_mode(src_mode)),
    )?;
    Ok(())
}

fn copy_dir_no_symlinks(src: &Path, dst: &Path) -> Result<(), PackError> {
    let src_cstr = path_to_cstr(src.as_os_str())?;
    let src_fd = open_dir_nofollow(None, &src_cstr)?;
    copy_dir_fd_no_symlinks(&src_fd, src, dst)
}

fn copy_dir_fd_no_symlinks(
    src_fd: &OwnedFd,
    src_path: &Path,
    dst: &Path,
) -> Result<(), PackError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src_path)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            return Err(PackError::Manifest(format!(
                "symlinks are not permitted in guest payload: {}",
                entry.path().display()
            )));
        }
        let name = entry.file_name();
        let name_cstr = path_to_cstr(&name)?;
        let target = dst.join(&name);
        if ft.is_dir() {
            let sub_fd = open_dir_nofollow(Some(src_fd.as_raw_fd()), &name_cstr)?;
            copy_dir_fd_no_symlinks(&sub_fd, &entry.path(), &target)?;
        } else if ft.is_file() {
            let mut src_file = open_regular_nofollow(Some(src_fd.as_raw_fd()), &name_cstr)?;
            let mode = src_file.metadata()?.mode();
            copy_regular_file(&mut src_file, mode, &target)?;
        } else {
            return Err(PackError::Manifest(format!(
                "non-regular entry is not permitted in guest payload: {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn runtime_arch_app_metadata_and_mode_guards() {
        assert!(valid_runtime_arch_bytes(b"aarch64"));
        assert!(valid_runtime_arch_bytes(b"amd64"));
        assert!(!valid_runtime_arch_bytes(b"riscv64"));

        assert!(valid_app_name_bytes(b"Atrium Demo"));
        assert!(!valid_app_name_bytes(b""));
        assert!(!valid_app_name_bytes(b"   "));
        assert!(!valid_app_name_bytes(b"bad\"quote"));
        assert!(!valid_app_name_bytes(b"bad\\slash"));
        assert!(!valid_app_name_bytes(&[b'a'; 129]));

        assert!(valid_app_version_bytes(b"1.2.3-rc1+build4"));
        assert!(!valid_app_version_bytes(b""));
        assert!(!valid_app_version_bytes(b"1.0\n[capabilities]"));
        assert!(!valid_app_version_bytes(&[b'1'; 65]));

        assert_eq!(sanitize_guest_file_mode(0o4777), 0o755);
        assert_eq!(sanitize_guest_file_mode(0o2664), 0o644);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_app_version_bytes_bounded_and_charset() {
        let oversized = [b'1'; MAX_VERSION_LEN + 1];
        assert!(!valid_app_version_bytes(&oversized));
        assert!(!valid_app_version_bytes(&[]));

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let slice = &buf[..len];
        if valid_app_version_bytes(slice) {
            assert!(!slice.is_empty());
            assert!(slice.len() <= MAX_VERSION_LEN);
            assert!(slice[0] != b'"' && slice[0] != b'\\' && slice[0] != b'\n');
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_app_name_bytes_blocks_toml_injection_and_controls() {
        let oversized = [b'a'; MAX_APP_NAME_LEN + 1];
        assert!(!valid_app_name_bytes(&oversized));
        assert!(!valid_app_name_bytes(&[]));

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let slice = &buf[..len];
        if valid_app_name_bytes(slice) {
            assert!(!slice.is_empty());
            let mut i = 0;
            while i < slice.len() {
                let c = slice[i];
                assert!(c >= 0x20 && c != 0x7f);
                assert!(c != b'"' && c != b'\\');
                i += 1;
            }
        }
    }

    #[kani::proof]
    fn prove_sanitize_guest_file_mode_and_runtime_arch() {
        let mode: u32 = kani::any();
        let sanitized = sanitize_guest_file_mode(mode);
        assert_eq!(sanitized & !0o755, 0);
        assert_eq!(sanitized & 0o7022, 0);

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let arch: [u8; 8] = kani::any();
        let s = &arch[..len];
        if valid_runtime_arch_bytes(s) {
            assert!(s == b"aarch64" || s == b"amd64");
        }
    }
}
