//! The manifest TRUST gate — shared by **every** user-app launch vector so the
//! check is uniform, not copied per path.
//!
//! ★★ IT IS ITS OWN CRATE BECAUSE THAT CLAIM WAS NOT TRUE. While this lived
//! inside the daemon binary, `atrium-launch` carried a second copy that already
//! disagreed with it — that one refused when no publishers were installed,
//! this one warned and allowed — and the CLI's local fallback path had no gate
//! at all. A module that says it is shared has to be reachable by the things
//! that must share it. A manifest's capabilities are honoured
//! only if a trusted publisher signed it (keyed Sigstore, `portcullis-sig`): an
//! unsigned / tampered / untrusted manifest is refused before any cap is granted
//! or any jail created. Applies to *any* app under `/var/lib/atrium/apps`,
//! whichever way it is launched (`Request::Launch`, the session/stdio path, …).
//!
//! System services (`/etc/atrium/services.d`) are a *different* trust root — the
//! operator installed them into the base — and are intentionally out of scope for
//! third-party publisher signatures.
//!
//! ★★ THE UNCONFIGURED CASE IS THE WHOLE DESIGN PROBLEM.
//!
//! With no publisher keys installed, this gate used to warn and allow. That is
//! defensible for a fresh developer machine — enforcement turns on the moment
//! the first key is installed — and indefensible for anything that launches
//! jails continuously, where an unsigned-manifest window stops being a one-off
//! and becomes a standing condition.
//!
//! Two mechanisms, because those are two different questions:
//!
//!   - `require_signatures` is the OPERATOR's answer, read from
//!     `/etc/atrium/trust.toml`, default off so no existing machine changes
//!     behaviour by being upgraded.
//!   - `Demand::Required` is the CALLER's answer, for a lane that must not run
//!     unsigned whatever the machine is set to — the Navigator's jailed document
//!     workers being the case this was built for. A caller can demand more than
//!     the operator configured. It can never demand less.
//!
//! ★ AND A MALFORMED CONFIG FAILS CLOSED. An absent file is a decision (the
//! documented default); an unparsable one is an accident, and reading an
//! accident as permission is the same fail-open bug one level up.

use std::path::{Path, PathBuf};

/// The trusted-publisher set lives here (`*.pem`). Which publishers Portcullis
/// will honour is Atrium policy.
pub const PUBLISHERS_DIR: &str = "/etc/atrium/publishers";

/// Operator trust settings.
pub const TRUST_CONFIG: &str = "/etc/atrium/trust.toml";

/// The machine's own **dev publisher** (homes.md §5.3, W5): portcullisd's
/// key for what a person's workspace builds and Runs. It signs only app ids
/// under [`DEV_PREFIX`], and only it may: a dev bundle is verified against
/// this key alone, and this key verifies nothing else, so a third party's
/// publisher can't pose as a dev build or the reverse.
pub const DEV_PUBLISHER_DIR: &str = "/var/db/atrium/dev-publisher";
/// opifexd's state (opifex.md §7.5, §6.5): `installed.toml` says where each
/// app came from; `catalogs/<slug>/catalog.toml` holds a third-party
/// catalog's publishers as this machine replayed them from its log.
pub const OPIFEX_STATE: &str = "/var/db/atrium/opifex";

/// Where the platform's own components are (the dock, the bar, the login
/// screen), one directory per id. No installer writes there.
pub const COMPONENTS_DIR: &str = "/usr/local/share/atrium/apps";

/// Is `app_id` one of the platform's components? The id is then the
/// platform's alone: what an app may do is decided by its id, so no package
/// may be installed, launched or read under it.
pub fn is_component(app_id: &str) -> bool { component_in(Path::new(COMPONENTS_DIR), app_id) }

/// Anything but a plain "not there" counts as one.
fn component_in(dir: &Path, app_id: &str) -> bool {
    match std::fs::symlink_metadata(dir.join(app_id).join("atrium.toml")) {
        Ok(_) => true,
        Err(e) => !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory),
    }
}

/// App ids of dev bundles: `dev.<workspace>.<the manifest's id>`.
pub const DEV_PREFIX: &str = "dev.";

/// Is this app id a dev build's?
pub fn is_dev(app_id: &str) -> bool { app_id.starts_with(DEV_PREFIX) }

/// How badly the caller needs a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Demand {
    /// Whatever the machine is configured for.
    PolicyDefault,
    /// ★ This launch must not proceed unsigned, whatever the machine says. Used
    /// by lanes that run jails continuously rather than at a person's request.
    Required,
}

#[derive(Debug, Clone)]
pub struct Trust {
    publishers_dir: PathBuf,
    require_signatures: bool,
    dev_dir: PathBuf,
    opifex_state: PathBuf,
    components_dir: PathBuf,
}

impl Default for Trust {
    fn default() -> Self { Trust::load() }
}

impl Trust {
    /// Explicit settings — the constructor tests use, and the one to reach for
    /// when a caller already knows its policy.
    pub fn new(publishers_dir: impl Into<PathBuf>, require_signatures: bool) -> Self {
        Trust { publishers_dir: publishers_dir.into(), require_signatures, dev_dir: PathBuf::from(DEV_PUBLISHER_DIR),
                opifex_state: PathBuf::from(OPIFEX_STATE), components_dir: PathBuf::from(COMPONENTS_DIR) }
    }

    /// Where opifexd's state is (tests).
    pub fn with_opifex_state(mut self, d: impl Into<PathBuf>) -> Self {
        self.opifex_state = d.into();
        self
    }

    /// Where the platform's components are (tests).
    pub fn with_components_dir(mut self, d: impl Into<PathBuf>) -> Self {
        self.components_dir = d.into();
        self
    }

    /// Refuse an id that is one of the platform's components ([`is_component`]).
    pub fn not_a_component(&self, app_id: &str) -> Result<(), String> {
        if component_in(&self.components_dir, app_id) {
            return Err(format!("{app_id} is part of the system: no package may take its id"));
        }
        Ok(())
    }

    /// Where the dev publisher's key is (tests).
    pub fn with_dev_dir(mut self, d: impl Into<PathBuf>) -> Self {
        self.dev_dir = d.into();
        self
    }

    /// Read the operator's settings from `TRUST_CONFIG`.
    pub fn load() -> Self { Trust::load_from(Path::new(TRUST_CONFIG), PUBLISHERS_DIR) }

    pub fn load_from(config: &Path, publishers_dir: impl Into<PathBuf>) -> Self {
        let publishers_dir = publishers_dir.into();
        let require_signatures = match std::fs::read_to_string(config) {
            // Absent is the documented default: a machine with no trust
            // configuration behaves as it always has.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                eprintln!("portcullis: {} cannot be read ({e}); \
                           REQUIRING signatures until it is fixed", config.display());
                true
            }
            Ok(text) => parse_trust_config(&text, Some(config)),
        };
        Trust { publishers_dir, require_signatures, dev_dir: PathBuf::from(DEV_PUBLISHER_DIR),
                opifex_state: PathBuf::from(OPIFEX_STATE), components_dir: PathBuf::from(COMPONENTS_DIR) }
    }

    /// Authenticate a side-loaded revision against this machine's publisher keys,
    /// including when a different catalog currently occupies the installed slot.
    pub fn verify_local_publisher(&self, text: &[u8], signature: &[u8]) -> Result<[u8;32], String> {
        let dir = self.publishers_dir.to_str().ok_or("invalid publisher directory")?;
        portcullis_sig::verify_trusted_publisher(text, signature, &load_trusted_publishers(dir))
            .map_err(|e| format!("untrusted local publisher: {e:?}"))
    }

    pub fn require_signatures(&self) -> bool { self.require_signatures }

    /// Verify the app tree's manifest signature.
    ///
    /// `Ok(())` = a trusted publisher signed it, or trust is unconfigured and
    /// neither the operator nor the caller demanded otherwise.
    pub fn verify(&self, tree: &Path, manifest_text: &str, demand: Demand)
        -> Result<(), String>
    {
        self.verify_publisher(tree, manifest_text, demand).map(|_| ())
    }

    /// Verify using already-read `atrium.toml.sig` bytes (when `sig_raw` is
    /// `None`, no signature file was present), avoiding disk re-reads.
    pub fn verify_with_sig(
        &self,
        tree: &Path,
        manifest_text: &str,
        sig_raw: Option<&[u8]>,
        demand: Demand,
    ) -> Result<(), String> {
        self.verify_publisher_with_sig(tree, manifest_text, Some(sig_raw), demand)
            .map(|_| ())
    }

    /// As [`Trust::verify`], and name the publisher: `Some(id)` (SHA-256 of
    /// the signing key's SPKI DER) when a trusted publisher signed it, `None`
    /// when trust is unconfigured and an unsigned manifest was allowed. The
    /// launcher records the id in the launch registry; services that bind
    /// data to an app (Arca) treat `None` as "no publisher identity".
    pub fn verify_publisher(&self, tree: &Path, manifest_text: &str, demand: Demand)
        -> Result<Option<[u8; 32]>, String>
    {
        self.verify_publisher_with_sig(tree, manifest_text, None, demand)
    }

    fn verify_publisher_with_sig(
        &self,
        tree: &Path,
        manifest_text: &str,
        sig_raw: Option<Option<&[u8]>>,
        demand: Demand,
    ) -> Result<Option<[u8; 32]>, String> {
        let sig_bytes = || -> Vec<u8> {
            match sig_raw {
                Some(Some(raw)) => decode_signature(raw),
                Some(None) => Vec::new(),
                None => manifest_signature(&tree.join("atrium.toml.sig")),
            }
        };
        let app_id = tree.file_name().and_then(|n| n.to_str());
        if let Some(id) = app_id.filter(|_| tree.parent() != Some(self.components_dir.as_path())) {
            self.not_a_component(id)?;
        }
        let is_dev_app = app_id.is_some_and(is_dev);
        let catalog_keys = if !is_dev_app {
            match app_id {
                Some(id) => self.catalog_publisher_keys(id)?,
                None => None,
            }
        } else {
            None
        };
        let publishers = if !is_dev_app && catalog_keys.is_none() {
            let dir = self.publishers_dir.to_str().ok_or_else(|| "invalid publisher directory".to_string())?;
            load_trusted_publishers(dir)
        } else {
            Vec::new()
        };
        match select_trust_lane(
            is_dev_app,
            catalog_keys.is_some(),
            !publishers.is_empty(),
            self.require_signatures,
            demand,
        ) {
            // ★ A dev bundle: the machine's dev key alone, never unsigned.
            TrustLane::DevOnly => {
                let key = std::fs::read_to_string(self.dev_dir.join("public.pem"))
                    .map_err(|_| "a dev build, and this machine has no dev publisher".to_string())?;
                let sig = sig_bytes();
                portcullis_sig::verify_trusted_publisher(manifest_text.as_bytes(), &sig, &[key])
                    .map(Some)
                    .map_err(|e| format!("a dev build not signed by this machine's dev publisher ({e:?})"))
            }
            // ★ An app from a third-party catalog: its publisher's keys in that
            // catalog alone, never unsigned (opifex.md §6.5, C7).
            TrustLane::CatalogOnly => {
                let id = app_id.unwrap_or_default();
                let keys = catalog_keys.unwrap_or_default();
                let sig = sig_bytes();
                portcullis_sig::verify_trusted_publisher(manifest_text.as_bytes(), &sig, &keys)
                    .map(Some)
                    .map_err(|e| format!("{id}: not signed by its catalog publisher's key ({e:?})"))
            }
            TrustLane::RefuseUnconfigured => Err(format!(
                "manifest trust is required but not configured: no publisher keys in {}",
                self.publishers_dir.display())),
            TrustLane::AllowUnsigned => {
                eprintln!(
                    "portcullisd: WARNING manifest trust not configured ({} empty); allowing UNSIGNED {}",
                    self.publishers_dir.display(), tree.display());
                Ok(None)
            }
            TrustLane::SystemPublishers => {
                let sig = sig_bytes();
                portcullis_sig::verify_trusted_publisher(manifest_text.as_bytes(), &sig, &publishers)
                    .map(|id| {
                        eprintln!("portcullis: {} manifest signature verified (trusted publisher)",
                                  tree.display());
                        Some(id)
                    })
                    .map_err(|e| format!("manifest not signed by a trusted publisher ({e:?})"))
            }
        }
    }
}

impl Trust {
    /// For an app opifexd installed from a third-party catalog
    /// (`installed.toml`: `source = "catalog:<slug>"` with
    /// `catalogs/<slug>/` present), the keys its publisher signs with: the
    /// current one and its past keys, so a tree installed before a rotation
    /// still checks. `Ok(None)`: not such an app, the ordinary gate decides.
    /// A record naming a publisher the catalog no longer has, or one whose
    /// prefixes don't cover the app, is refused rather than passed on.
    fn catalog_publisher_keys(&self, app_id: &str) -> Result<Option<Vec<String>>, String> {
        if self.opifex_state.join("activating.json").try_exists().map_err(|e| format!("package activation: {e}"))? {
            return Err("package activation is in progress; retry launch".into());
        }
        let text = match std::fs::read_to_string(self.opifex_state.join("installed.toml")) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("installed package records: {e}")),
        };
        let Some((slug, want)) = parse_installed_catalog_entry(&text, app_id, &self.opifex_state.display().to_string())? else {
            return Ok(None);
        };
        let dir = self.opifex_state.join("catalogs").join(&slug);
        if !dir.is_dir() {
            // The Atrium catalog (`catalog/`): its signers are the system's.
            return Ok(None);
        }
        let catalog_text = std::fs::read_to_string(dir.join("catalog.toml"))
            .map_err(|e| format!("{app_id}: catalog {slug}: {e}"))?;
        resolve_catalog_publisher_keys(&catalog_text, &slug, &want, app_id).map(Some)
    }
}

fn parse_trust_config(text: &str, config: Option<&Path>) -> bool {
    let label = config.map(|p| p.display().to_string()).unwrap_or_else(|| TRUST_CONFIG.to_string());
    match text.parse::<toml::Value>() {
        Ok(v) => match v.get("require_signatures") {
            None => false,
            Some(b) => match b.as_bool() {
                Some(flag) => flag,
                // ★ FAIL CLOSED: a present non-boolean setting is malformed.
                None => {
                    eprintln!("portcullis: {label} has non-boolean require_signatures; \
                               REQUIRING signatures until it is fixed");
                    true
                }
            },
        },
        // ★ FAIL CLOSED. A security setting whose file cannot be parsed
        // is an operator error, and guessing "permissive" would turn a
        // typo into an open door — silently, since the machine would
        // keep launching exactly as before.
        Err(e) => {
            eprintln!("portcullis: {label} is malformed ({e}); \
                       REQUIRING signatures until it is fixed");
            true
        }
    }
}

fn allows_unsigned(require_signatures: bool, demand: Demand, publishers_empty: bool) -> bool {
    publishers_empty && !require_signatures && demand == Demand::PolicyDefault
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustLane {
    DevOnly,
    CatalogOnly,
    SystemPublishers,
    AllowUnsigned,
    RefuseUnconfigured,
}

fn select_trust_lane(
    is_dev_app: bool,
    has_catalog_keys: bool,
    has_system_publishers: bool,
    require_signatures: bool,
    demand: Demand,
) -> TrustLane {
    if is_dev_app {
        TrustLane::DevOnly
    } else if has_catalog_keys {
        TrustLane::CatalogOnly
    } else if has_system_publishers {
        TrustLane::SystemPublishers
    } else if allows_unsigned(require_signatures, demand, true) {
        TrustLane::AllowUnsigned
    } else {
        TrustLane::RefuseUnconfigured
    }
}

fn valid_catalog_slug(slug: &str) -> bool {
    let b = slug.as_bytes();
    !b.is_empty() && !b.contains(&b'/') && !b.contains(&b'\\') && !b.starts_with(b".") && !b.windows(2).any(|w| w == b"..")
}

fn parse_installed_catalog_entry(
    installed_toml: &str,
    app_id: &str,
    state_label: &str,
) -> Result<Option<(String, String)>, String> {
    let installed: toml::Value = installed_toml.parse()
        .map_err(|e| format!("{state_label}/installed.toml is malformed ({e}); refusing catalog apps"))?;
    let Some(rec) = installed.get("app").and_then(|a| a.as_array())
        .and_then(|a| a.iter().find(|r| r.get("id").and_then(|v| v.as_str()) == Some(app_id))) else { return Ok(None) };
    let field = |k: &str| rec.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let Some(slug) = field("source").strip_prefix("catalog:") else { return Ok(None) };
    if !valid_catalog_slug(slug) {
        return Err(format!("{app_id}: installed from {:?}, not a catalog this machine follows", field("source")));
    }
    Ok(Some((slug.to_string(), field("publisher").to_string())))
}

fn check_publisher_prefix_and_keys(
    prefixes: &[&str],
    app_id: &str,
    key: Option<&str>,
    past_keys: &[&str],
) -> Option<Vec<String>> {
    if !prefixes.iter().any(|pre| !pre.is_empty() && app_id.starts_with(pre)) {
        return None;
    }
    let mut keys: Vec<String> = key.map(String::from).into_iter().collect();
    keys.extend(past_keys.iter().map(|s| (*s).to_string()));
    Some(keys)
}

fn resolve_catalog_publisher_keys(
    catalog_toml: &str,
    slug: &str,
    want: &str,
    app_id: &str,
) -> Result<Vec<String>, String> {
    let local: toml::Value = catalog_toml.parse()
        .map_err(|e| format!("{app_id}: catalog {slug}: {e}"))?;
    let p = local.get("publisher").and_then(|a| a.as_array())
        .and_then(|a| a.iter().find(|p| !want.is_empty() && p.get("id").and_then(|v| v.as_str()) == Some(want)))
        .ok_or_else(|| format!("{app_id}: its publisher {want:?} is no longer in catalog {slug}"))?;
    let strs = |k: &str| p.get(k).and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>()).unwrap_or_default();
    let prefixes = strs("prefixes");
    let past_keys = strs("past_keys");
    let key = p.get("key").and_then(|v| v.as_str());
    check_publisher_prefix_and_keys(&prefixes, app_id, key, &past_keys)
        .ok_or_else(|| format!("{app_id}: not under a domain its publisher {want} proved in catalog {slug}"))
}

/// Load every trusted-publisher public key (`*.pem`) from `dir`. Empty (missing
/// dir or no keys) = trust not yet configured.
pub fn load_trusted_publishers(dir: &str) -> Vec<String> {
    let mut keys = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("pem") {
                if let Ok(pem) = std::fs::read_to_string(&p) {
                    keys.push(pem);
                }
            }
        }
    }
    keys
}

/// Decode raw `atrium.toml.sig` bytes, accepting a DER signature
/// (openssl/cosign) or base64 text (cosign's on-disk form), auto-detected.
pub fn decode_signature(raw: &[u8]) -> Vec<u8> {
    if let Ok(s) = std::str::from_utf8(raw) {
        if let Ok(der) = portcullis_sig::sig_from_base64(s) {
            return der;
        }
    }
    raw.to_vec()
}

/// Read the manifest signature, accepting a DER signature (openssl/cosign) or
/// base64 text (cosign's on-disk form), auto-detected.
pub fn manifest_signature(sig_path: &Path) -> Vec<u8> {
    let raw = std::fs::read(sig_path).unwrap_or_default();
    decode_signature(&raw)
}

/// The machine's configured gate, at the operator's policy level.
pub fn verify(tree: &Path, manifest_text: &str) -> Result<(), String> {
    Trust::load().verify(tree, manifest_text, Demand::PolicyDefault)
}

/// As [`verify`], naming the publisher (see [`Trust::verify_publisher`]).
pub fn verify_publisher(tree: &Path, manifest_text: &str) -> Result<Option<[u8; 32]>, String> {
    Trust::load().verify_publisher(tree, manifest_text, Demand::PolicyDefault)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_bundles_take_the_dev_key_alone() {
        let d = tmp();
        let (k, p) = portcullis_sig::new_key([3; 32]).unwrap();
        let (k2, p2) = portcullis_sig::new_key([4; 32]).unwrap();
        std::fs::create_dir_all(d.path().join("dev")).unwrap();
        std::fs::write(d.path().join("dev/public.pem"), &p).unwrap();
        std::fs::create_dir_all(d.path().join("pubs")).unwrap();
        std::fs::write(d.path().join("pubs/a.pem"), &p2).unwrap();
        let t = Trust::new(d.path().join("pubs"), false).with_dev_dir(d.path().join("dev"));
        let text = "[app]\nid = \"dev.scratch.hello\"\n";
        let tree = d.path().join("dev.scratch.hello");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("atrium.toml.sig"), portcullis_sig::sign(text.as_bytes(), &k).unwrap()).unwrap();
        t.verify(&tree, text, Demand::PolicyDefault).expect("signed by the dev key");
        // A publisher's signature doesn't make a dev build.
        std::fs::write(tree.join("atrium.toml.sig"), portcullis_sig::sign(text.as_bytes(), &k2).unwrap()).unwrap();
        assert!(t.verify(&tree, text, Demand::PolicyDefault).is_err());
        // And the dev key signs nothing else.
        let other = d.path().join("org.x.y");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("atrium.toml.sig"), portcullis_sig::sign(b"x", &k).unwrap()).unwrap();
        assert!(t.verify(&other, "x", Demand::PolicyDefault).is_err());
    }

    fn tmp() -> tempfile::TempDir { tempfile::tempdir().expect("tempdir") }

    /// ★ The default must not change behaviour on an existing machine: no
    /// config file, no publishers, launch proceeds with the warning.
    #[test]
    fn unconfigured_still_allows_by_default() {
        let d = tmp();
        let t = Trust::load_from(&d.path().join("absent.toml"), d.path().join("no-keys"));
        assert!(!t.require_signatures());
        t.verify(d.path(), "[app]\n", Demand::PolicyDefault)
            .expect("an unconfigured machine keeps working");
    }

    /// ★ The operator turns it on and the same launch is refused, naming the
    /// directory an operator has to populate.
    #[test]
    fn require_signatures_refuses_when_trust_is_unconfigured() {
        let d = tmp();
        let cfg = d.path().join("trust.toml");
        std::fs::write(&cfg, "require_signatures = true\n").unwrap();
        let keys = d.path().join("no-keys");
        let t = Trust::load_from(&cfg, &keys);
        assert!(t.require_signatures());
        let why = t.verify(d.path(), "[app]\n", Demand::PolicyDefault)
            .expect_err("must refuse");
        assert!(why.contains(keys.to_str().unwrap()), "{why}");
    }

    /// ★★ A CALLER CAN DEMAND MORE THAN THE MACHINE CONFIGURES. This is the
    /// jailed-worker lane: it runs jails continuously, so it must not run
    /// unsigned even on a dev box that still allows it for ordinary apps.
    #[test]
    fn a_caller_can_require_signatures_the_operator_did_not() {
        let d = tmp();
        let t = Trust::new(d.path().join("no-keys"), false);
        t.verify(d.path(), "[app]\n", Demand::PolicyDefault).expect("ordinary launches proceed");
        t.verify(d.path(), "[app]\n", Demand::Required)
            .expect_err("a demanding caller must be refused");
    }

    /// ★ AND IT CAN NEVER DEMAND LESS. With the operator requiring signatures,
    /// `PolicyDefault` does not relax anything — there is no call that opts out.
    #[test]
    fn no_caller_can_opt_out_of_the_operators_requirement() {
        let d = tmp();
        let t = Trust::new(d.path().join("no-keys"), true);
        for demand in [Demand::PolicyDefault, Demand::Required] {
            t.verify(d.path(), "[app]\n", demand)
                .unwrap_err();
        }
    }

    /// ★★★ A MALFORMED CONFIG FAILS CLOSED. An absent file is a decision; an
    /// unparsable one is an accident, and reading an accident as permission
    /// would leave the machine launching exactly as before with nothing to
    /// show that its security setting never took effect.
    #[test]
    fn a_malformed_config_requires_signatures() {
        let d = tmp();
        let cfg = d.path().join("trust.toml");
        std::fs::write(&cfg, "require_signatures = = = yes\n").unwrap();
        let t = Trust::load_from(&cfg, d.path().join("no-keys"));
        assert!(t.require_signatures(), "a broken config read as permission");
        t.verify(d.path(), "[app]\n", Demand::PolicyDefault).unwrap_err();
    }

    /// A config that parses but says nothing keeps the documented default —
    /// only a malformed file is treated as an accident.
    #[test]
    fn an_empty_config_keeps_the_default() {
        let d = tmp();
        let cfg = d.path().join("trust.toml");
        std::fs::write(&cfg, "# nothing here\n").unwrap();
        assert!(!Trust::load_from(&cfg, d.path().join("no-keys")).require_signatures());
    }

    #[test]
    fn require_signatures_false_is_honoured_when_written_explicitly() {
        let d = tmp();
        let cfg = d.path().join("trust.toml");
        std::fs::write(&cfg, "require_signatures = false\n").unwrap();
        assert!(!Trust::load_from(&cfg, d.path().join("no-keys")).require_signatures());
    }

    /// ★ Once publishers ARE installed, an unsigned manifest is refused whatever
    /// the setting says — the setting governs the unconfigured case only, and
    /// must not become a way to weaken a configured machine.
    #[test]
    fn installed_publishers_refuse_an_unsigned_manifest_regardless_of_the_setting() {
        let d = tmp();
        let keys = d.path().join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        // Not a usable key, but enough to make the set non-empty: the point is
        // that the unsigned path is no longer reachable.
        std::fs::write(keys.join("p.pem"), "-----BEGIN PUBLIC KEY-----\nx\n-----END PUBLIC KEY-----\n").unwrap();
        for require in [false, true] {
            let t = Trust::new(&keys, require);
            t.verify(d.path(), "[app]\n", Demand::PolicyDefault)
                .expect_err("an unsigned manifest must be refused once trust is configured");
        }
    }

    /// A package under a component's id is refused however well it is signed;
    /// the component itself, and every other id, are not.
    #[test]
    fn a_package_with_a_components_id_is_refused() {
        let d = tmp();
        let (key, pem) = portcullis_sig::new_key([9; 32]).unwrap();
        std::fs::create_dir_all(d.path().join("pubs")).unwrap();
        std::fs::write(d.path().join("pubs/a.pem"), &pem).unwrap();
        let components = d.path().join("components");
        let t = Trust::new(d.path().join("pubs"), true).with_opifex_state(d.path().join("none")).with_components_dir(&components);
        let put = |dir: &Path, id: &str| {
            let tree = dir.join(id);
            std::fs::create_dir_all(&tree).unwrap();
            let text = format!("[app]\nid = \"{id}\"\n");
            std::fs::write(tree.join("atrium.toml"), &text).unwrap();
            std::fs::write(tree.join("atrium.toml.sig"), portcullis_sig::sign(text.as_bytes(), &key).unwrap()).unwrap();
            (tree, text)
        };
        let apps = d.path().join("apps");
        let (tree, text) = put(&apps, "org.example.dock");
        t.verify(&tree, &text, Demand::Required).expect("no component of that id yet");
        let (own, own_text) = put(&components, "org.example.dock");
        let why = t.verify(&tree, &text, Demand::Required).expect_err("the id is the component's now");
        assert!(why.contains("part of the system"), "{why}");
        t.verify(&own, &own_text, Demand::Required).expect("the component itself");
        let (tree, text) = put(&apps, "org.example.other");
        t.verify(&tree, &text, Demand::Required).expect("another id");
    }

    /// ★ An app from a third-party catalog launches on its publisher's key in
    /// that catalog (current or past), whatever /etc/atrium/publishers holds,
    /// and on nothing else.
    #[test]
    fn third_party_catalog_apps_take_their_publishers_keys() {
        let d = tmp();
        let (old, old_pem) = portcullis_sig::new_key([5; 32]).unwrap();
        let (cur, cur_pem) = portcullis_sig::new_key([6; 32]).unwrap();
        let (other, other_pem) = portcullis_sig::new_key([7; 32]).unwrap();
        let st = d.path().join("opifex");
        std::fs::create_dir_all(st.join("catalogs/acme")).unwrap();
        let q = |s: &str| format!("{s:?}");
        std::fs::write(st.join("catalogs/acme/catalog.toml"), format!(
            "name = \"acme\"\nsize = 1\n[[publisher]]\nid = \"pub:00aa\"\nname = \"Acme\"\ndomains = [\"acme.example\"]\n\
             prefixes = [\"example.acme.\"]\nkinds = [\"app\"]\nkey = {}\nkey_id = \"x\"\npast = [\"y\"]\npast_keys = [{}]\n",
            q(&cur_pem), q(&old_pem))).unwrap();
        let rec = |id: &str, source: &str, publisher: &str| format!(
            "[[app]]\nid = \"{id}\"\nversion = \"1\"\nkind = \"app\"\npublisher = \"{publisher}\"\nsource = \"{source}\"\ninstalled_by = 0\ntime = 0\n");
        std::fs::write(st.join("installed.toml"), [
            rec("example.acme.notes", "catalog:acme", "pub:00aa"),
            rec("org.other.app", "catalog:acme", "pub:00aa"),
            rec("example.acme.gone", "catalog:acme", "pub:ffff"),
            rec("org.side.load", "side-load", "abc"),
        ].concat()).unwrap();
        // A system publisher is configured: it signs nothing of the catalog's.
        std::fs::create_dir_all(d.path().join("pubs")).unwrap();
        std::fs::write(d.path().join("pubs/sys.pem"), &other_pem).unwrap();
        let t = Trust::new(d.path().join("pubs"), true).with_opifex_state(&st);
        let app = |id: &str, key: &str| {
            let tree = d.path().join("apps").join(id);
            std::fs::create_dir_all(&tree).unwrap();
            let text = format!("[app]\nid = \"{id}\"\n");
            std::fs::write(tree.join("atrium.toml.sig"), portcullis_sig::sign(text.as_bytes(), key).unwrap()).unwrap();
            (tree, text)
        };
        let (tree, text) = app("example.acme.notes", &cur);
        let id = t.verify_publisher(&tree, &text, Demand::PolicyDefault).expect("current key");
        assert_eq!(id, Some(portcullis_sig::publisher_id(&cur_pem).unwrap()));
        let (tree, text) = app("example.acme.notes", &old);
        t.verify(&tree, &text, Demand::PolicyDefault).expect("a past key: installed before a rotation");
        let (tree, text) = app("example.acme.notes", &other);
        t.verify(&tree, &text, Demand::PolicyDefault).expect_err("a system publisher doesn't sign for the catalog's");
        let (tree, text) = app("org.other.app", &cur);
        let why = t.verify(&tree, &text, Demand::PolicyDefault).expect_err("outside its proved domains");
        assert!(why.contains("proved"), "{why}");
        let (tree, text) = app("example.acme.gone", &cur);
        t.verify(&tree, &text, Demand::PolicyDefault).expect_err("a publisher the catalog dropped");
        // Not from a third-party catalog: the ordinary gate.
        let (tree, text) = app("org.side.load", &other);
        t.verify(&tree, &text, Demand::PolicyDefault).expect("system publisher");
        let (tree, text) = app("org.side.load", &cur);
        t.verify(&tree, &text, Demand::PolicyDefault).expect_err("the catalog publisher's key isn't a system one");
    }

    #[test]
    fn non_bool_require_signatures_fails_closed() {
        let d = tmp();
        let cfg = d.path().join("trust.toml");
        std::fs::write(&cfg, "require_signatures = \"false\"\n").unwrap();
        let t = Trust::load_from(&cfg, d.path().join("no-keys"));
        assert!(t.require_signatures(), "non-boolean require_signatures must fail closed");
        t.verify(d.path(), "[app]\n", Demand::PolicyDefault).unwrap_err();
    }

    #[test]
    fn unreadable_non_utf8_config_fails_closed() {
        let d = tmp();
        let cfg = d.path().join("trust.toml");
        std::fs::write(&cfg, b"\xff\xfe\xfd").unwrap();
        let t = Trust::load_from(&cfg, d.path().join("no-keys"));
        assert!(t.require_signatures(), "corrupt config must fail closed");
        t.verify(d.path(), "[app]\n", Demand::PolicyDefault).unwrap_err();
    }

    #[test]
    fn pure_trust_helpers_work_without_fs() {
        assert!(is_dev("dev.ws.app"));
        assert!(!is_dev("org.atrium.app"));
        assert!(!parse_trust_config("", None));
        assert!(!parse_trust_config("require_signatures = false\n", None));
        assert!(parse_trust_config("require_signatures = true\n", None));
        assert!(parse_trust_config("require_signatures = \"no\"\n", None));
        assert!(parse_trust_config("= broken", None));
        assert!(allows_unsigned(false, Demand::PolicyDefault, true));
        assert!(!allows_unsigned(true, Demand::PolicyDefault, true));
        assert!(!allows_unsigned(false, Demand::Required, true));
        assert!(!allows_unsigned(false, Demand::PolicyDefault, false));
        assert!(valid_catalog_slug("acme-1"));
        assert!(!valid_catalog_slug(""));
        assert!(!valid_catalog_slug("../evil"));
        assert!(!valid_catalog_slug("a\\b"));
        assert_eq!(decode_signature(b"YWJj"), b"abc");
        assert_eq!(decode_signature(b"\xff\x00"), b"\xff\x00");
        assert!(parse_installed_catalog_entry("=bad", "org.x", "st").is_err());
        assert_eq!(parse_installed_catalog_entry("", "org.x", "st").unwrap(), None);
        let keys = resolve_catalog_publisher_keys(
            "[[publisher]]\nid = \"p1\"\nprefixes = [\"org.x.\"]\nkey = \"K1\"\npast_keys = [\"K0\"]\n",
            "acme",
            "p1",
            "org.x.app",
        ).unwrap();
        assert_eq!(keys, vec!["K1", "K0"]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn trust_policy_gate_fails_closed() {
        let req: bool = kani::any();
        let pubs_empty: bool = kani::any();
        let demand = if kani::any() { Demand::PolicyDefault } else { Demand::Required };
        let allowed = allows_unsigned(req, demand, pubs_empty);
        if req || demand == Demand::Required || !pubs_empty {
            assert!(!allowed);
        } else {
            assert!(allowed);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn trust_is_dev_and_slug_validation_fail_closed() {
        let raw: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        kani::assume(raw[..len].iter().all(|b| b.is_ascii()));
        // SAFETY: every byte in `raw[..len]` was constrained to ASCII (< 0x80), which is valid UTF-8.
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        assert_eq!(is_dev(s), s.starts_with("dev."));
        let valid = valid_catalog_slug(s);
        let b = &raw[..len];
        let has_dotdot = (1..len).any(|i| b[i - 1] == b'.' && b[i] == b'.');
        let has_slash = (0..len).any(|i| b[i] == b'/' || b[i] == b'\\');
        if len == 0 || has_slash || b[0] == b'.' || has_dotdot {
            assert!(!valid);
        }
    }

    #[kani::proof]
    fn trust_select_lane_fails_closed() {
        let is_dev_app: bool = kani::any();
        let has_catalog: bool = kani::any();
        let has_sys: bool = kani::any();
        let req_sig: bool = kani::any();
        let demand = if kani::any() { Demand::PolicyDefault } else { Demand::Required };
        let lane = select_trust_lane(is_dev_app, has_catalog, has_sys, req_sig, demand);
        if is_dev_app {
            assert_eq!(lane, TrustLane::DevOnly);
        } else if has_catalog {
            assert_eq!(lane, TrustLane::CatalogOnly);
        } else if has_sys {
            assert_eq!(lane, TrustLane::SystemPublishers);
        } else if req_sig || demand == Demand::Required {
            assert_eq!(lane, TrustLane::RefuseUnconfigured);
        } else {
            assert_eq!(lane, TrustLane::AllowUnsigned);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn trust_catalog_prefix_lookup_fails_closed() {
        let pre_bytes: [u8; 4] = kani::any();
        let plen: usize = kani::any();
        kani::assume(plen <= pre_bytes.len());
        kani::assume(pre_bytes[..plen].iter().all(|b| b.is_ascii()));
        let app_bytes: [u8; 6] = kani::any();
        let alen: usize = kani::any();
        kani::assume(alen <= app_bytes.len());
        kani::assume(app_bytes[..alen].iter().all(|b| b.is_ascii()));
        // SAFETY: both slices were constrained to ASCII (< 0x80), which is valid UTF-8.
        let pre = unsafe { std::str::from_utf8_unchecked(&pre_bytes[..plen]) };
        // SAFETY: both slices were constrained to ASCII (< 0x80), which is valid UTF-8.
        let app = unsafe { std::str::from_utf8_unchecked(&app_bytes[..alen]) };
        assert!(check_publisher_prefix_and_keys(&[""], app, Some("k"), &[]).is_none());
        let res = check_publisher_prefix_and_keys(&[pre], app, Some("k"), &["k0"]);
        if pre.is_empty() || !app.starts_with(pre) {
            assert!(res.is_none());
        } else {
            assert_eq!(res.as_deref(), Some(["k".to_string(), "k0".to_string()].as_slice()));
        }
    }
}
