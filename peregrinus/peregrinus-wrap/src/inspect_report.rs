//! Shared `InspectReport` schema exchanged between `peregrinus-wrap-inspect`
//! and the outer `peregrinus-wrap` orchestrator.

use peregrinus_manifest::{validate_rel_path, Mode, Target};
use serde::{Deserialize, Serialize};

use crate::pe_elf::ProbeKind;
use crate::zip_safe::{MAX_FILE_BYTES, MAX_PATH_BYTES, MAX_TOTAL_BYTES, MAX_ZIP_ENTRIES};

/// Maximum JSON report bytes accepted from the inspector child stdout (4 MiB).
pub const MAX_INSPECT_REPORT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InspectKind {
    Pe32Plus,
    Elf64,
    Zip,
}

impl From<ProbeKind> for InspectKind {
    fn from(k: ProbeKind) -> Self {
        match k {
            ProbeKind::Pe32Plus => Self::Pe32Plus,
            ProbeKind::Elf64 => Self::Elf64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractedFile {
    pub path: String,
    pub size: u64,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectReport {
    pub kind: InspectKind,
    pub target: Target,
    pub detected_mode: Mode,
    pub entrypoint: String,
    pub extracted_files: Vec<ExtractedFile>,
    pub cap_entered: bool,
}

/// Validate an untrusted `InspectReport` received from the inspector process.
pub fn validate_report(report: &InspectReport) -> Result<(), String> {
    if report.extracted_files.is_empty() {
        return Err("inspector produced zero extracted files".into());
    }
    if report.extracted_files.len() > MAX_ZIP_ENTRIES {
        return Err("inspector extracted_files exceeds MAX_ZIP_ENTRIES".into());
    }
    validate_rel_path("entrypoint", &report.entrypoint).map_err(|e| e.to_string())?;
    if report.entrypoint.len() > MAX_PATH_BYTES {
        return Err("entrypoint exceeds MAX_PATH_BYTES".into());
    }

    let mut total: u64 = 0;
    let mut found_entry = false;
    let mut seen = std::collections::HashSet::with_capacity(report.extracted_files.len());
    for f in &report.extracted_files {
        validate_rel_path("extracted_file", &f.path).map_err(|e| e.to_string())?;
        if f.path.len() > MAX_PATH_BYTES {
            return Err(format!("extracted file {:?} exceeds MAX_PATH_BYTES", f.path));
        }
        if !seen.insert(f.path.to_ascii_lowercase()) {
            return Err(format!("duplicate extracted file {:?}", f.path));
        }
        if f.size > MAX_FILE_BYTES {
            return Err(format!("extracted file {:?} exceeds MAX_FILE_BYTES", f.path));
        }
        total = total
            .checked_add(f.size)
            .ok_or_else(|| "extracted file total overflow".to_owned())?;
        if total > MAX_TOTAL_BYTES {
            return Err("extracted file total exceeds MAX_TOTAL_BYTES".into());
        }
        if f.path == report.entrypoint {
            found_entry = true;
        }
    }
    if !found_entry {
        return Err(format!(
            "entrypoint {:?} missing from extracted_files",
            report.entrypoint
        ));
    }
    Ok(())
}

/// Validate a single filename hint passed as `--entry-name`.
pub fn validate_entry_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name.len() > 128 {
        return Err("entry name must be 1..=128 bytes".into());
    }
    if name == "." || name == ".." {
        return Err("entry name cannot be '.' or '..'".into());
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return Err("entry name must be a plain filename without path separators".into());
    }
    if name.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err("entry name contains control or NUL byte".into());
    }
    Ok(name)
}
