//! A separately signed companion to the v1 log. Old clients keep consuming
//! the package log; a missing advisory feed leaves coverage unknown.
use crate::{catalogs::Cat, installed::Record};
use opifex_catalog as oc;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

pub const FEED: &str = "advisories-v1.json";
pub const LIMIT: u64 = 1024 * 1024;
const MAX_ITEMS: usize = 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub issuer: String,
    pub id: String,
    pub sequence: u64,
    pub component: String,
    /// Optional signed package scope, for statements about a publisher's own app.
    #[serde(default)]
    pub app: String,
    /// Exact upstream revisions, or exact SHA-256 file digests for base files.
    pub affected: Vec<String>,
    /// Exact signed app manifest digests carrying a publisher backport.
    #[serde(default)]
    pub fixed: Vec<String>,
    /// For a backport, (upstream issuer, advisory id). The signed app scope
    /// and exact manifest digest bind this exception to one publisher's build.
    #[serde(default)]
    pub addresses: Option<(String, String)>,
    #[serde(default)]
    pub withdrawn: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed<T> {
    pub body: T,
    pub signature: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub name: String,
    pub serial: u64,
    pub expires: u64,
    pub notices: Vec<Signed<Notice>>,
}

fn message<T: Serialize>(tag: &str, body: &T) -> Result<Vec<u8>, String> {
    let mut bytes = format!("atrium-opifex-{tag}-v1\n").into_bytes();
    serde_json::to_writer(&mut bytes, body).map_err(|e| e.to_string())?;
    Ok(bytes)
}

pub fn sign<T: Serialize>(tag: &str, body: T, key: &str) -> Result<Signed<T>, String> {
    use base64::Engine;
    let sig = portcullis_sig::sign(&message(tag, &body)?, key)
        .map_err(|e| format!("sign advisory: {e:?}"))?;
    Ok(Signed {
        body,
        signature: base64::engine::general_purpose::STANDARD.encode(sig),
    })
}

fn verifies<T: Serialize>(tag: &str, signed: &Signed<T>, key: &str) -> Result<bool, String> {
    let signature = portcullis_sig::sig_from_base64(&signed.signature)
        .map_err(|_| "invalid advisory signature")?;
    Ok(portcullis_sig::verify_one(&message(tag, &signed.body)?, &signature, key).is_ok())
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub last_success: u64,
    #[serde(default)]
    pub last_attempt: u64,
    #[serde(default)]
    pub catalog_success: u64,
    #[serde(default)]
    pub catalog_error: bool,
    pub error: String,
    pub snapshot: Snapshot,
}

pub fn saved(dir: &Path) -> Result<Status, String> {
    match fs::read(dir.join("advisory-status.json")) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| format!("advisory state: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Status::default()),
        Err(e) => Err(e.to_string()),
    }
}

fn token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| b.is_ascii_graphic())
}

fn check(cat: &Cat, old: &Snapshot, bytes: &[u8], now: u64) -> Result<Snapshot, String> {
    if bytes.len() > LIMIT as usize {
        return Err("advisory feed exceeds limit".into());
    }
    let signed: Signed<Snapshot> =
        serde_json::from_slice(bytes).map_err(|e| format!("advisory feed: {e}"))?;
    let new = &signed.body;
    if new.serial == 0
        || new.serial < old.serial
        || (new.serial == old.serial && new != old)
        || new.expires <= now
        || new.expires > now.saturating_add(14 * 86400)
        || new.notices.len() > MAX_ITEMS
    {
        return Err("expired, inconsistent or oversized advisory snapshot".into());
    }
    let root = cat.client.root()?;
    let local = cat.client.local()?;
    if new.name != root.name
        || root.expires <= now
        || !root
            .with_role("catalog")
            .any(|k| k.counts_at(local.size) && verifies("feed", &signed, &k.pem) == Ok(true))
    {
        return Err("advisory feed is not signed by this catalog".into());
    }
    let proofs = cat.proofs();
    let mut previous: BTreeMap<_, _> = old
        .notices
        .iter()
        .map(|s| ((&s.body.issuer, &s.body.id), s))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for s in &new.notices {
        let n = &s.body;
        let key = (&n.issuer, &n.id);
        if !seen.insert(key)
            || !token(&n.id)
            || n.sequence == 0
            || !token(&n.component)
            || n.affected.len() > 256
            || n.fixed.len() > 256
            || !n.affected.iter().all(|x| token(x))
            || n.addresses.as_ref().is_some_and(|(issuer, id)| {
                !token(issuer)
                    || !token(id)
                    || n.app.is_empty()
                    || n.fixed.is_empty()
                    || !n.affected.is_empty()
            })
            || !n.fixed.iter().all(|x| oc::unhex32(x).is_some())
            || (n.app.is_empty() && !n.fixed.is_empty())
        {
            return Err("invalid advisory selectors or duplicate advisory".into());
        }
        if let Some(accepted) = previous.remove(&key) {
            // Key rotation does not invalidate an unchanged statement already
            // authenticated locally. Every amendment requires current authority.
            if accepted == s {
                continue;
            }
            let p = &accepted.body;
            if n.sequence < p.sequence
                || (n.sequence == p.sequence && n != p)
                || n.component != p.component
                || n.app != p.app
                || n.addresses != p.addresses
            {
                return Err("advisory changed scope or rewound".into());
            }
        }
        let scope = if n.app.is_empty() {
            n.component
                .split_once(':')
                .ok_or("component namespace missing")?
                .0
        } else {
            &n.app
        };
        if !cat.third_party() && n.issuer == "platform" {
            if !root.with_role("platform").any(|k| {
                k.counts_at(local.size)
                    && (scope == "base" && n.app.is_empty()
                        || k.prefixes.iter().any(|p| scope.starts_with(p)))
                    && verifies("notice", s, &k.pem) == Ok(true)
            }) {
                return Err("platform advisory outside signing scope".into());
            }
        } else {
            let p = local
                .publishers
                .iter()
                .find(|p| p.id == n.issuer)
                .ok_or("unknown advisory issuer")?;
            if !p.kinds.iter().any(|k| k == "app" || n.app.is_empty() && k == "runtime")
                || !p.domains.iter().any(|d| {
                    let prefix = oc::publisher::prefix_of(d);
                    (scope == prefix.trim_end_matches('.') || scope.starts_with(&prefix))
                        && proofs
                            .proofs
                            .iter()
                            .any(|v| v.domain == *d && v.publisher == p.id)
                })
                || !verifies("notice", s, &p.key)?
            {
                return Err("advisory outside verified publisher scope".into());
            }
        }
    }
    if !previous.is_empty() {
        return Err("advisory disappeared without a signed withdrawal".into());
    }
    Ok(signed.body)
}

/// Keep the last checked snapshot on failure. Each catalog has its own clock.
pub fn refresh(
    cat: &Cat,
    package_ok: bool,
    fetched: Result<Vec<u8>, String>,
    now: u64,
) -> Result<(), String> {
    let mut state = saved(&cat.client.dir)?;
    state.last_attempt = now;
    state.catalog_error = !package_ok;
    if package_ok {
        state.catalog_success = now;
    }
    match fetched.and_then(|b| check(cat, &state.snapshot, &b, now)) {
        Ok(snapshot) => {
            state.snapshot = snapshot;
            state.last_success = now;
            state.error.clear();
        }
        Err(e) => state.error = e.chars().take(240).collect(),
    }
    crate::revision::write(
        &cat.client.dir.join("advisory-status.json"),
        &serde_json::to_vec(&state).map_err(|e| e.to_string())?,
    )
}

impl Notice {
    pub(crate) fn affects_runtime(&self, runtime: &crate::shared_runtime::Receipt) -> bool {
        self.component == runtime.project && (self.affected.contains(&runtime.version)
            || runtime.libraries.iter().any(|(_,sha)| self.affected.contains(&format!("sha256:{sha}"))))
    }

    pub fn matches_runtime(&self, rec: &Record) -> bool {
        rec.runtimes.iter().any(|r| self.affects_runtime(r))
    }

    pub fn owns_build(&self, rec: &Record, source: &str) -> bool {
        !self.app.is_empty()
            && self.app == rec.id
            && rec.source == source
            && (self.issuer == "platform" && !rec.publisher.starts_with("pub:")
                || self.issuer == rec.publisher)
    }

    pub fn matches(&self, rec: &Record, source: &str) -> bool {
        if self.withdrawn || self.addresses.is_some() {
            return false;
        }
        if !self.app.is_empty()
            && (!self.owns_build(rec, source) || self.fixed.contains(&rec.manifest_sha256) && !self.matches_runtime(rec))
        {
            return false;
        }
        if let Some(path) = self.component.strip_prefix("base:") {
            return self.issuer == "platform"
                && rec
                    .base
                    .iter()
                    .any(|(p, h)| p == path && self.affected.contains(h));
        }
        rec.inventory.as_ref().is_some_and(|inv| {
            inv.components.iter().any(|c| {
                c.project == self.component
                    && (self.affected.contains(&c.revision)
                        || self.affected.contains(&format!("sha256:{}", c.sha256)))
                    && !rec.base.iter().any(|(p, _)| p == &c.path)
            })
        })
    }
}
