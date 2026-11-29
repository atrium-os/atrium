//! Signed, architecture-specific shared library packages.
use portcullis_toml::validate::{is_valid_app_id, runtime_token};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub kind: String,
    pub runtime: Runtime,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub id: String,
    pub version: String,
    pub abi: String,
    pub arch: String,
    /// Namespaced identity used in component advisories.
    pub project: String,
    pub libraries: Vec<String>,
    #[serde(default)]
    pub content: String,
}

impl Package {
    pub fn parse(text: &str) -> Result<Self, String> {
        let p: Self = toml::from_str(text).map_err(|e| format!("runtime manifest: {e}"))?;
        let r = &p.runtime;
        if p.kind != "runtime"
            || !is_valid_app_id(&r.id)
            || r.id.len() > 128
            || !runtime_token(&r.version)
            || !runtime_token(&r.abi)
            || !matches!(r.arch.as_str(), "aarch64" | "amd64")
            || !r
                .project
                .split_once(':')
                .is_some_and(|(ns, id)| runtime_token(ns) && runtime_token(id))
            || portcullis_toml::layer::content_digest(&r.content).is_none()
            || r.libraries.is_empty()
            || r.libraries.len() > 64
        {
            return Err("invalid runtime identity, architecture, content or library list".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for name in &r.libraries {
            if !runtime_token(name)
                || !name
                    .strip_prefix("lib")
                    .and_then(|s| s.split_once(".so"))
                    .is_some_and(|(stem, suffix)| {
                        !stem.is_empty()
                            && (suffix.is_empty()
                                || suffix.strip_prefix('.').is_some_and(|v| {
                                    v.split('.').all(|n| {
                                        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                                    })
                                }))
                    })
                || !seen.insert(name)
            {
                return Err("expected distinct shared-library sonames".into());
            }
        }
        Ok(p)
    }
}
