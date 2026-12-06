//! Packager for `org.atrium.runtime.peregrinus` Opifex shared runtimes and
//! Peregrinus `.insula` application bundles.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use opifex_catalog::runtime::{Package as RuntimePackage, Runtime as RuntimeInfo};
use peregrinus_manifest::{validate_rel_path, Mode, PeregrinusManifest, Target};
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
    pub entrypoint: String,
    pub launch_bin: PathBuf,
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
pub fn pack_runtime(spec: &RuntimePackSpec) -> Result<RuntimeInfo, PackError> {
    if !matches!(spec.arch.as_str(), "aarch64" | "amd64") {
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

/// Render least-privilege `atrium.toml` text delegating `org.atrium.runtime.peregrinus`.
///
/// - CLI mode requests only `syscalls = "app"` (no graphics, no network, no audio, no files).
/// - GUI mode adds `graphics = "fresco"` (no network, no audio, no files).
pub fn render_app_atrium_toml(spec: &AppPackSpec) -> Result<String, PackError> {
    if !is_valid_app_id(&spec.app_id) || spec.app_id.len() > 128 {
        return Err(PackError::Manifest(format!(
            "invalid app_id {:?}",
            spec.app_id
        )));
    }
    if spec.app_name.trim().is_empty()
        || spec.app_name.len() > 128
        || spec
            .app_name
            .chars()
            .any(|c| c.is_control() || c == '"' || c == '\\')
    {
        return Err(PackError::Manifest("invalid app_name".into()));
    }
    if spec.app_version.trim().is_empty()
        || !spec
            .app_version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err(PackError::Manifest("invalid app_version".into()));
    }
    if !portcullis_toml::validate::runtime_token(&spec.runtime_abi) {
        return Err(PackError::Manifest("invalid runtime_abi token".into()));
    }

    let graphics_line = match spec.mode {
        Mode::Gui => "graphics = \"fresco\"\n",
        Mode::Cli => "",
    };
    let toml_text = format!(
        "[app]\n\
         id = \"{id}\"\n\
         name = \"{name}\"\n\
         version = \"{ver}\"\n\
         entry = \"bin/launch\"\n\
         \n\
         [capabilities]\n\
         syscalls = \"app\"\n\
         {graphics_line}\
         \n\
         [[shared-runtime]]\n\
         id = \"{rt_id}\"\n\
         catalog = \"atrium\"\n\
         publisher = \"platform\"\n\
         abi = \"{abi}\"\n",
        id = spec.app_id,
        name = spec.app_name,
        ver = spec.app_version,
        rt_id = RUNTIME_ID,
        abi = spec.runtime_abi,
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
        entrypoint: spec.entrypoint.clone(),
        guest_image: spec.guest_image.clone(),
        args: Vec::new(),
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
    if !spec.launch_bin.is_file() {
        return Err(PackError::Manifest(format!(
            "launch binary {} does not exist",
            spec.launch_bin.display()
        )));
    }
    let atrium_toml = render_app_atrium_toml(spec)?;
    let peregrinus_toml = render_peregrinus_toml(spec)?;

    if spec.out_dir.exists() {
        fs::remove_dir_all(&spec.out_dir)?;
    }
    fs::create_dir_all(spec.out_dir.join("bin"))?;
    fs::create_dir_all(spec.out_dir.join("guest"))?;

    let dst_launch = spec.out_dir.join("bin/launch");
    fs::copy(&spec.launch_bin, &dst_launch)?;
    fs::set_permissions(&dst_launch, fs::Permissions::from_mode(0o755))?;

    match (&spec.guest_source, &spec.guest_image) {
        (Some(src), _) if src.is_dir() => {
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
        (Some(src), Some(img)) if src.is_file() => {
            if fs::symlink_metadata(src)?.file_type().is_symlink() {
                return Err(PackError::Manifest(format!(
                    "symlinks are not permitted in guest payload: {}",
                    src.display()
                )));
            }
            let target = spec.out_dir.join(img);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(src, &target)?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        }
        (Some(src), None) if src.is_file() => {
            if fs::symlink_metadata(src)?.file_type().is_symlink() {
                return Err(PackError::Manifest(format!(
                    "symlinks are not permitted in guest payload: {}",
                    src.display()
                )));
            }
            let target = spec.out_dir.join(&spec.entrypoint);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(src, target)?;
        }
        (Some(src), _) => {
            return Err(PackError::Manifest(format!(
                "guest source {} not found",
                src.display()
            )));
        }
        (None, Some(img)) => {
            let target = spec.out_dir.join(img);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, b"PEREGRINUS-MOCK-GUEST-PAYLOAD\n")?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        }
        (None, None) => {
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

fn copy_dir_no_symlinks(src: &Path, dst: &Path) -> Result<(), PackError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            return Err(PackError::Manifest(format!(
                "symlinks are not permitted in guest payload: {}",
                entry.path().display()
            )));
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_no_symlinks(&entry.path(), &target)?;
        } else if ft.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
