//! Renderer extension generation leases and active-worker authority enforcement.
//!
//! Wires `opifex::renderer::ArtifactLease` (`Generation` / `Output`) and
//! `opifex::renderer::evaluate_active_worker` into Portcullis's launch,
//! revocation, and teardown paths:
//!
//! - Every running renderer worker holding a `[bundle.renderer]` dependency
//!   acquires a durable `LeaseKind::Generation` hard link before launch and
//!   releases it deterministically on teardown (via [`GenerationLeaseGuard`]).
//! - Derived `LeaseKind::Output` leases ([`OutputLeaseHandle`]) live
//!   independently from the worker generation so compositor BO imports keep
//!   the immutable renderer artifact pinned across title upgrades, rollbacks,
//!   and worker exit until compositor retirement.
//! - Authority re-evaluation checks the current snapshot via
//!   `opifex::renderer::evaluate_active_worker`, failing closed to
//!   [`WorkerAction::Terminate`] when an authority snapshot is missing,
//!   corrupt, expired, or declares `terminate-running`, while honoring
//!   `finish-current` for already-admitted generations.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use opifex::renderer::{
    evaluate_active_worker, open_release, ActiveWorkerDecision, ArtifactLease, GenerationReceipt,
    LeaseKind, Pinned,
};
use portcullis_toml::Manifest;

/// Hard bound on concurrently tracked renderer generations (matches Opifex's
/// `MAX_ACTIVE_LEASES` ceiling).
pub const MAX_TRACKED_GENERATIONS: usize = 4096;

/// Hard bound on output leases derived from any single generation.
pub const MAX_OUTPUT_LEASES_PER_GEN: usize = 64;

/// Hard bound on output leases retained directly in the registry.
pub const MAX_RETAINED_OUTPUTS: usize = 4096;

/// Current authority state of a tracked renderer generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerAuthorityState {
    /// Authorized under the latest evaluated authority snapshot.
    Authorized,
    /// No longer authorized for new launches, but current authority declares
    /// `finish-current` so this already-admitted generation may finish.
    Draining { reason: String },
    /// Must be terminated immediately (`terminate-running` or untrusted/missing snapshot).
    Terminated { reason: String },
}

/// Action produced by re-evaluating an active renderer generation against
/// current vendor authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerAction {
    /// Generation remains authorized.
    KeepRunning,
    /// Generation is marked draining (`finish-current`): do not kill it, and
    /// refuse new launches under this withdrawn authority.
    FinishCurrent {
        generation_id: u64,
        jail_name: String,
        app_id: String,
        reason: String,
    },
    /// Generation must be terminated immediately.
    Terminate {
        generation_id: u64,
        jail_name: String,
        app_id: String,
        reason: String,
    },
}

struct TrackedGeneration {
    jail_name: String,
    app_id: String,
    receipt: GenerationReceipt,
    generation_lease: ArtifactLease,
    state: WorkerAuthorityState,
    derived_outputs: usize,
}

struct RegistryInner {
    next_generation_id: u64,
    next_output_id: u64,
    generations: HashMap<u64, TrackedGeneration>,
    retained_outputs: HashMap<u64, OutputLeaseHandle>,
}

/// Independent, durable `LeaseKind::Output` handle derived from an active
/// generation lease. May outlive the worker generation and any installed or
/// rollback revisions until the compositor retires its imported BO.
pub struct OutputLeaseHandle {
    registry: Arc<RendererLeaseRegistry>,
    output_lease_id: u64,
    generation_id: u64,
    app_id: String,
    lease: Option<ArtifactLease>,
    digest: [u8; 32],
    namespace: String,
}

impl OutputLeaseHandle {
    pub fn id(&self) -> u64 {
        self.output_lease_id
    }

    pub fn generation_id(&self) -> u64 {
        self.generation_id
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn file(&self) -> Option<&File> {
        self.lease.as_ref().map(|l| &l.file)
    }

    /// Explicitly retire the underlying `Output` lease link.
    pub fn retire(mut self) -> Result<(), String> {
        let res = match self.lease.take() {
            Some(lease) => {
                let r = lease.retire();
                self.registry.on_output_lease_retired(self.generation_id);
                r
            }
            None => Ok(()),
        };
        res
    }
}

impl Drop for OutputLeaseHandle {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            let _ = lease.retire();
            self.registry.on_output_lease_retired(self.generation_id);
        }
    }
}

/// RAII guard for a running renderer worker's `Generation` lease.
///
/// Dropping this guard deterministically retires the `Generation` lease link in
/// `renderer-store/leases/` while leaving any independently derived
/// [`OutputLeaseHandle`]s pinned until compositor retirement.
pub struct GenerationLeaseGuard {
    registry: Arc<RendererLeaseRegistry>,
    generation_id: u64,
    retired: bool,
    pub receipt: GenerationReceipt,
    pub file: File,
}

impl GenerationLeaseGuard {
    pub fn generation_id(&self) -> u64 {
        self.generation_id
    }

    /// Derive an independent `LeaseKind::Output` lease for a retained renderer
    /// output handed to the compositor.
    pub fn derive_output_lease(&self) -> Result<OutputLeaseHandle, String> {
        if self.retired {
            return Err("renderer generation lease already retired".into());
        }
        self.registry.derive_output_lease(self.generation_id)
    }

    /// Re-evaluate current vendor authority for this running generation.
    pub fn evaluate(&self) -> WorkerAction {
        if self.retired {
            return WorkerAction::KeepRunning;
        }
        self.registry.reevaluate_generation(self.generation_id)
    }

    /// Explicitly retire this generation's lease before drop.
    pub fn retire(mut self) -> Result<(), String> {
        if self.retired {
            return Ok(());
        }
        self.retired = true;
        self.registry.retire_generation(self.generation_id)
    }
}

impl Drop for GenerationLeaseGuard {
    fn drop(&mut self) {
        if !self.retired {
            self.retired = true;
            let _ = self.registry.retire_generation(self.generation_id);
        }
    }
}

/// Daemon-wide registry of active renderer worker generation leases and
/// compositor-retained output leases.
pub struct RendererLeaseRegistry {
    root: PathBuf,
    state: PathBuf,
    inner: Mutex<RegistryInner>,
}

impl RendererLeaseRegistry {
    pub fn new(root: impl Into<PathBuf>, state: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            state: state.into(),
            inner: Mutex::new(RegistryInner {
                next_generation_id: 1,
                next_output_id: 1,
                generations: HashMap::new(),
                retained_outputs: HashMap::new(),
            }),
        }
    }

    /// The daemon's singleton registry backed by `/var/lib/atrium` and
    /// `portcullis_trust::OPIFEX_STATE`.
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<RendererLeaseRegistry>> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            Arc::new(Self::new(
                Path::new("/var/lib/atrium"),
                Path::new(portcullis_trust::OPIFEX_STATE),
            ))
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    /// Admit an already-verified [`Pinned`] renderer artifact, acquiring its
    /// durable `LeaseKind::Generation` lease and registering it for authority
    /// re-evaluation.
    pub fn admit_pinned(
        self: &Arc<Self>,
        jail_name: impl Into<String>,
        pinned: Pinned,
    ) -> Result<GenerationLeaseGuard, String> {
        let jail_name = jail_name.into();
        if jail_name.is_empty() || jail_name.len() > 128 {
            return Err("invalid renderer worker jail name".into());
        }
        // Fail-closed pre-check capacity before creating a store hard link.
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.generations.len() >= MAX_TRACKED_GENERATIONS {
                return Err("too many active renderer worker generations".into());
            }
        }
        let generation_lease = pinned.acquire_generation_lease(&self.root, &self.state)?;
        if generation_lease.kind != LeaseKind::Generation {
            let _ = generation_lease.retire();
            return Err("unexpected renderer lease kind".into());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generations.len() >= MAX_TRACKED_GENERATIONS {
            drop(inner);
            let _ = generation_lease.retire();
            return Err("too many active renderer worker generations".into());
        }
        let generation_id = inner.next_generation_id;
        inner.next_generation_id = inner
            .next_generation_id
            .checked_add(1)
            .ok_or("renderer generation id space exhausted")?;
        let app_id = pinned.receipt.title.clone();
        let receipt = pinned.receipt.clone();
        inner.generations.insert(
            generation_id,
            TrackedGeneration {
                jail_name,
                app_id,
                receipt: pinned.receipt,
                generation_lease,
                state: WorkerAuthorityState::Authorized,
                derived_outputs: 0,
            },
        );
        Ok(GenerationLeaseGuard {
            registry: Arc::clone(self),
            generation_id,
            retired: false,
            receipt,
            file: pinned.file,
        })
    }

    /// If `manifest` declares `[bundle.renderer]`, resolve its verified
    /// installed Opifex release, check current vendor authority fail-closed,
    /// and acquire a durable `Generation` lease for `jail_name`.
    ///
    /// Returns `Ok(None)` for ordinary apps/workers without `[bundle.renderer]`.
    pub fn admit_installed_if_declared(
        self: &Arc<Self>,
        app_id: &str,
        jail_name: &str,
        manifest: &Manifest,
        trust: &portcullis_trust::Trust,
    ) -> Result<Option<GenerationLeaseGuard>, String> {
        if app_id.len() > 128 || !portcullis_toml::validate::is_valid_app_id(app_id) {
            return Err("invalid renderer app id".into());
        }
        if manifest
            .bundle
            .as_ref()
            .and_then(|b| b.renderer.as_ref())
            .is_none()
        {
            return Ok(None);
        }
        let tree = self.root.join("apps").join(app_id);
        let rec = opifex::revision::at(&tree, &self.state)?
            .ok_or_else(|| format!("{app_id}: renderer extension requires a verified Opifex revision"))?;
        let expected_rev = opifex::revision::key(&rec)?;
        let pinned = open_release(&self.root, &self.state, app_id, &expected_rev, trust)?;
        self.admit_pinned(jail_name, pinned).map(Some)
    }

    /// Derive an independent `LeaseKind::Output` lease from an active
    /// generation. Refuses terminated or unknown generations and enforces
    /// [`MAX_OUTPUT_LEASES_PER_GEN`] concurrent live derived leases.
    pub fn derive_output_lease(
        self: &Arc<Self>,
        generation_id: u64,
    ) -> Result<OutputLeaseHandle, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let output_lease_id = inner.next_output_id;
        let next_after = output_lease_id
            .checked_add(1)
            .ok_or("output lease id space exhausted")?;
        let (lease, app_id, digest, namespace) = {
            let entry = inner
                .generations
                .get_mut(&generation_id)
                .ok_or("unknown renderer generation")?;
            if matches!(entry.state, WorkerAuthorityState::Terminated { .. }) {
                return Err("cannot derive output lease from terminated renderer generation".into());
            }
            if entry.derived_outputs >= MAX_OUTPUT_LEASES_PER_GEN {
                return Err("generation exceeded maximum derived output leases".into());
            }
            let lease = entry.generation_lease.derive_output_lease()?;
            entry.derived_outputs += 1;
            let digest = lease.digest;
            let namespace = lease.namespace.clone();
            let app_id = entry.app_id.clone();
            (lease, app_id, digest, namespace)
        };
        inner.next_output_id = next_after;
        Ok(OutputLeaseHandle {
            registry: Arc::clone(self),
            output_lease_id,
            generation_id,
            app_id,
            lease: Some(lease),
            digest,
            namespace,
        })
    }

    fn on_output_lease_retired(&self, generation_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.generations.get_mut(&generation_id) {
            entry.derived_outputs = entry.derived_outputs.saturating_sub(1);
        }
    }

    /// Park a derived output lease in the registry's compositor-retention table
    /// until compositor retirement explicitly calls [`Self::retire_retained_output`].
    pub fn retain_output_lease(&self, handle: OutputLeaseHandle) -> Result<u64, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.retained_outputs.len() >= MAX_RETAINED_OUTPUTS {
            return Err("too many retained renderer output leases".into());
        }
        let id = handle.output_lease_id;
        inner.retained_outputs.insert(id, handle);
        Ok(id)
    }

    /// Retire a compositor-retained output lease by id. Returns `Ok(true)` if
    /// present and retired, `Ok(false)` if already retired.
    pub fn retire_retained_output(&self, output_lease_id: u64) -> Result<bool, String> {
        let handle = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.retained_outputs.remove(&output_lease_id)
        };
        match handle {
            Some(h) => {
                h.retire()?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Retire a running generation's `Generation` lease. Any independently
    /// derived or retained `Output` leases remain pinned until retired.
    pub fn retire_generation(&self, generation_id: u64) -> Result<(), String> {
        let removed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.generations.remove(&generation_id)
        };
        match removed {
            Some(entry) => entry.generation_lease.retire(),
            None => Ok(()),
        }
    }

    /// Re-evaluate a single running generation against current vendor
    /// authority. Missing, corrupt, or expired snapshots fail closed to
    /// [`WorkerAction::Terminate`].
    pub fn reevaluate_generation(&self, generation_id: u64) -> WorkerAction {
        let snapshot = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.generations.get(&generation_id).map(|g| {
                (
                    g.jail_name.clone(),
                    g.app_id.clone(),
                    g.receipt.clone(),
                )
            })
        };
        let Some((jail_name, app_id, receipt)) = snapshot else {
            return WorkerAction::KeepRunning;
        };
        let decision = evaluate_active_worker(&self.state, &receipt);
        let (next_state, action) = match decision {
            ActiveWorkerDecision::Continue => (
                WorkerAuthorityState::Authorized,
                WorkerAction::KeepRunning,
            ),
            ActiveWorkerDecision::FinishCurrent { reason } => (
                WorkerAuthorityState::Draining {
                    reason: reason.clone(),
                },
                WorkerAction::FinishCurrent {
                    generation_id,
                    jail_name,
                    app_id,
                    reason,
                },
            ),
            ActiveWorkerDecision::Terminate { reason } => (
                WorkerAuthorityState::Terminated {
                    reason: reason.clone(),
                },
                WorkerAction::Terminate {
                    generation_id,
                    jail_name,
                    app_id,
                    reason,
                },
            ),
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.generations.get_mut(&generation_id) {
            entry.state = next_state;
        }
        action
    }

    /// Re-evaluate all active generations belonging to `app_id`.
    pub fn reevaluate_app(&self, app_id: &str) -> Vec<WorkerAction> {
        let ids: Vec<u64> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .generations
                .iter()
                .filter(|(_, g)| g.app_id == app_id)
                .map(|(&id, _)| id)
                .collect()
        };
        ids.into_iter()
            .map(|id| self.reevaluate_generation(id))
            .collect()
    }

    /// Re-evaluate every active renderer generation.
    pub fn reevaluate_all(&self) -> Vec<WorkerAction> {
        let ids: Vec<u64> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.generations.keys().copied().collect()
        };
        ids.into_iter()
            .map(|id| self.reevaluate_generation(id))
            .collect()
    }

    /// Apply a batch of authority decisions, invoking `terminate` strictly for
    /// `WorkerAction::Terminate` entries (never for `FinishCurrent` or
    /// `KeepRunning`).
    pub fn enforce_actions(
        actions: &[WorkerAction],
        mut terminate: impl FnMut(&str, u64, &str, &str),
    ) {
        for action in actions {
            if let WorkerAction::Terminate {
                generation_id,
                jail_name,
                app_id,
                reason,
            } = action
            {
                terminate(jail_name, *generation_id, app_id, reason);
            }
        }
    }

    pub fn active_generation_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generations
            .len()
    }

    pub fn retained_output_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retained_outputs
            .len()
    }

    pub fn generation_state(&self, generation_id: u64) -> Option<WorkerAuthorityState> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generations
            .get(&generation_id)
            .map(|g| g.state.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use opifex::installed::Record;
    use opifex::renderer::{self, Use};
    use portcullis_toml::schema::{RendererDependency, RendererMode};
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    const NS: &str = "com.vendor.render";
    const VENDOR: &str = "vendor-alpha";
    const APP_A: &str = "com.studio.game.a";
    const APP_B: &str = "com.studio.game.b";
    const EXPIRY: u64 = 4_102_444_800;

    struct KeyPair {
        sk: String,
        pk: String,
    }

    fn key(seed: u8) -> KeyPair {
        let mut raw = [0u8; 32];
        raw[31] = seed;
        let (sk, pk) = portcullis_sig::new_key(raw).unwrap();
        KeyPair { sk, pk }
    }

    fn sign_b64(data: &[u8], k: &KeyPair) -> String {
        let der = portcullis_sig::sign(data, &k.sk).unwrap();
        base64::engine::general_purpose::STANDARD.encode(der)
    }

    fn publisher_hex(k: &KeyPair) -> String {
        opifex::content::hex(&portcullis_sig::publisher_id(&k.pk).unwrap())
    }

    fn authority_toml(
        ns: &str,
        vendor: &str,
        pkg_keys: &[&KeyPair],
        grant_keys: &[&KeyPair],
        key_epoch: u64,
        active_workers: &str,
        withdrawn: &[String],
        withdrawn_packages: &[String],
        expires: u64,
    ) -> Vec<u8> {
        let policy = serde_json::json!({
            "namespace": ns,
            "vendor": vendor,
            "package_keys": pkg_keys.iter().map(|k| &k.pk).collect::<Vec<_>>(),
            "grant_keys": grant_keys.iter().map(|k| &k.pk).collect::<Vec<_>>(),
            "expires": expires,
            "key_epoch": key_epoch,
            "active_workers": active_workers,
            "withdrawn": withdrawn,
            "withdrawn_packages": withdrawn_packages,
        });
        toml::to_string(&policy).unwrap().into_bytes()
    }

    struct World {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        state: PathBuf,
        trust: portcullis_trust::Trust,
        plat: KeyPair,
    }

    impl World {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let d = tmp.path();
            let plat = key(2);
            fs::create_dir_all(d.join("pubs")).unwrap();
            fs::write(d.join("pubs/game.pem"), &plat.pk).unwrap();
            let root = d.join("root");
            let state = d.join("state");
            fs::create_dir_all(root.join("apps")).unwrap();
            fs::create_dir_all(&state).unwrap();
            let trust = portcullis_trust::Trust::new(d.join("pubs"), true);
            Self {
                _tmp: tmp,
                root,
                state,
                trust,
                plat,
            }
        }

        fn install(
            &self,
            id: &str,
            version: &str,
            dep: Option<&RendererDependency>,
            artifact: Option<&[u8]>,
        ) {
            let staging = opifex::app::state(&self.root).join("staging");
            fs::create_dir_all(&staging).unwrap();
            let stage = staging.join(format!("stage-{id}-{version}"));
            let _ = fs::remove_dir_all(&stage);
            fs::create_dir_all(stage.join("bin")).unwrap();
            let entry = stage.join("bin/run");
            fs::write(&entry, b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(bytes) = artifact {
                fs::write(stage.join("renderer.f3x"), bytes).unwrap();
            }
            let mut m = format!(
                "[app]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"{version}\"\nentry = \"bin/run\"\n\n[capabilities]\ngraphics = \"fresco\"\n"
            );
            if let Some(dep) = dep {
                m.push_str("\n[bundle.renderer]\n");
                m.push_str(&toml::to_string(dep).unwrap());
            }
            fs::write(stage.join("atrium.toml"), m).unwrap();
            let manifest = opifex::app::pack(&stage, Some(&self.plat.sk)).unwrap();
            let manifest_raw = fs::read(stage.join("atrium.toml")).unwrap();
            let manifest_sha256 = opifex::content::hex(&Sha256::digest(&manifest_raw));
            let content = manifest
                .bundle
                .as_ref()
                .and_then(|b| b.content.clone())
                .unwrap_or_default();
            let rec = Record {
                id: id.into(),
                version: version.into(),
                kind: "app".into(),
                publisher: publisher_hex(&self.plat),
                source: "side-load".into(),
                archive_sha256: String::new(),
                content,
                installed_by: 0,
                time: 1,
                verified_rps: Vec::new(),
                recoveries: 0,
                base: Vec::new(),
                arch: portcullis_toml::layer::host_arch().into(),
                manifest_sha256,
                inventory: None,
                runtimes: Vec::new(),
            };
            opifex::revision::activate(
                &self.root,
                &self.state,
                &stage,
                &rec,
                &manifest,
                &self.trust,
                true,
            )
            .unwrap();
        }

        fn manifest(&self, id: &str) -> Manifest {
            let text = fs::read_to_string(self.root.join("apps").join(id).join("atrium.toml")).unwrap();
            Manifest::from_str(&text).unwrap()
        }

        fn lease_count(&self) -> usize {
            let dir = self.state.join("renderer-store/leases");
            if !dir.exists() {
                return 0;
            }
            fs::read_dir(dir).unwrap().count()
        }

        fn object_path(&self, bytes: &[u8]) -> PathBuf {
            let h = opifex::content::hex(&Sha256::digest(bytes));
            self.state.join("renderer-store/objects").join(h)
        }
    }

    fn signed_dep(
        mode: RendererMode,
        ns: &str,
        bytes: &[u8],
        pkg_k: &KeyPair,
        grant_k: Option<&KeyPair>,
        publisher: &str,
        title: &str,
    ) -> (RendererDependency, Option<String>) {
        let digest = format!("sha256:{}", opifex::content::hex(&Sha256::digest(bytes)));
        let mut dep = RendererDependency {
            namespace: ns.into(),
            digest,
            mode,
            package_signature: None,
            grant_signature: None,
            expires: None,
            project: None,
            purpose: None,
        };
        if mode != RendererMode::TitlePrivate {
            let stmt = renderer::package_statement(VENDOR, &dep).unwrap();
            dep.package_signature = Some(sign_b64(&stmt, pkg_k));
        }
        let grant_hash = if let Some(gk) = grant_k {
            dep.expires = Some(EXPIRY);
            let stmt = renderer::grant_statement(VENDOR, &dep, "side-load", publisher, title, Use::Release).unwrap();
            dep.grant_signature = Some(sign_b64(&stmt, gk));
            Some(opifex::content::hex(&Sha256::digest(&stmt)))
        } else {
            None
        };
        (dep, grant_hash)
    }

    fn read_all(mut f: &File) -> Vec<u8> {
        use std::io::Seek;
        f.rewind().unwrap();
        let mut out = Vec::new();
        f.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn launch_acquires_generation_lease_and_teardown_retires_while_output_lease_pins_object() {
        let w = World::new();
        let pkg_k = key(6);
        let grant_k = key(7);
        let pub_hex = publisher_hex(&w.plat);
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
        )
        .unwrap();

        let b1 = b"portcullisd-renderer-v1";
        let b2 = b"portcullisd-renderer-v2";
        let b3 = b"portcullisd-renderer-v3";

        w.install(NS, "1", None, Some(b1));
        let (dep_a1, _) = signed_dep(RendererMode::Shared, NS, b1, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        w.install(APP_A, "1", Some(&dep_a1), None);

        let reg = Arc::new(RendererLeaseRegistry::new(&w.root, &w.state));
        let manifest_a1 = w.manifest(APP_A);
        let guard = reg
            .admit_installed_if_declared(APP_A, "app-game-a-gen1", &manifest_a1, &w.trust)
            .unwrap()
            .expect("renderer extension must acquire generation lease");
        assert_eq!(reg.active_generation_count(), 1);
        assert_eq!(w.lease_count(), 1);
        assert_eq!(read_all(&guard.file), b1);

        // Derive an independent Output lease for compositor import.
        let out_lease = guard.derive_output_lease().unwrap();
        assert_eq!(w.lease_count(), 2);
        let out_id = reg.retain_output_lease(out_lease).unwrap();
        assert_eq!(reg.retained_output_count(), 1);

        // Upgrade title through v2 and v3 so v1 is no longer installed or rollback.
        w.install(NS, "2", None, Some(b2));
        let (dep_a2, _) = signed_dep(RendererMode::Shared, NS, b2, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        w.install(APP_A, "2", Some(&dep_a2), None);

        w.install(NS, "3", None, Some(b3));
        let (dep_a3, _) = signed_dep(RendererMode::Shared, NS, b3, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        w.install(APP_A, "3", Some(&dep_a3), None);

        // Teardown of worker generation drops `gen-*` lease, but `out-*` still pins v1!
        drop(guard);
        assert_eq!(reg.active_generation_count(), 0);
        assert_eq!(w.lease_count(), 1, "only the compositor output lease remains");
        opifex::revision::collect_unused(&w.root, &w.state).unwrap();
        assert!(
            w.object_path(b1).exists(),
            "v1 immutable artifact must stay pinned while compositor output lease is held"
        );

        // Compositor retires output lease -> GC reclaims v1 cleanly while keeping v2/v3.
        assert!(reg.retire_retained_output(out_id).unwrap());
        assert_eq!(reg.retained_output_count(), 0);
        assert_eq!(w.lease_count(), 0);
        opifex::revision::collect_unused(&w.root, &w.state).unwrap();
        assert!(!w.object_path(b1).exists(), "v1 artifact collected once output lease retired");
        assert!(w.object_path(b2).exists(), "rollback v2 retained");
        assert!(w.object_path(b3).exists(), "active v3 retained");
    }

    #[test]
    fn finish_current_vs_terminate_and_fail_closed_on_missing_or_corrupt_authority() {
        let w = World::new();
        let pkg_k = key(8);
        let grant_k = key(9);
        let pub_hex = publisher_hex(&w.plat);
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
        )
        .unwrap();

        let bytes = b"shared-shader-bundle-v1";
        w.install(NS, "1", None, Some(bytes));
        let (dep_a, grant_a) = signed_dep(RendererMode::Shared, NS, bytes, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        let (dep_b, _) = signed_dep(RendererMode::Shared, NS, bytes, &pkg_k, Some(&grant_k), &pub_hex, APP_B);
        w.install(APP_A, "1", Some(&dep_a), None);
        w.install(APP_B, "1", Some(&dep_b), None);

        let reg = Arc::new(RendererLeaseRegistry::new(&w.root, &w.state));
        let guard_a = reg
            .admit_installed_if_declared(APP_A, "jail-a", &w.manifest(APP_A), &w.trust)
            .unwrap()
            .unwrap();
        let guard_b = reg
            .admit_installed_if_declared(APP_B, "jail-b", &w.manifest(APP_B), &w.trust)
            .unwrap()
            .unwrap();
        assert_eq!(guard_a.evaluate(), WorkerAction::KeepRunning);
        assert_eq!(guard_b.evaluate(), WorkerAction::KeepRunning);

        // 1. Withdraw A's grant under `finish-current`: A transitions to Draining (not killed),
        //    new launch of A is refused, sibling B stays Authorized.
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(
                NS,
                VENDOR,
                &[&pkg_k],
                &[&grant_k],
                2,
                "finish-current",
                &[grant_a.clone().unwrap()],
                &[],
                EXPIRY,
            ),
        )
        .unwrap();
        let actions = reg.reevaluate_all();
        let mut terminated = Vec::new();
        RendererLeaseRegistry::enforce_actions(&actions, |jail, _, _, _| terminated.push(jail.to_string()));
        assert!(terminated.is_empty(), "finish-current must not terminate already-running workers");
        assert!(matches!(
            reg.generation_state(guard_a.generation_id()),
            Some(WorkerAuthorityState::Draining { ref reason }) if reason.contains("withdrawn")
        ));
        assert_eq!(
            reg.generation_state(guard_b.generation_id()),
            Some(WorkerAuthorityState::Authorized)
        );
        // New launch of A is refused immediately.
        assert!(
            reg.admit_installed_if_declared(APP_A, "jail-a-new", &w.manifest(APP_A), &w.trust)
                .is_err()
        );
        // Draining A can still pin its in-flight output before closing.
        let out_a = guard_a.derive_output_lease().unwrap();
        out_a.retire().unwrap();

        // 2. Escalate to `terminate-running`: A must be terminated, sibling B keeps running.
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(
                NS,
                VENDOR,
                &[&pkg_k],
                &[&grant_k],
                3,
                "terminate-running",
                &[grant_a.unwrap()],
                &[],
                EXPIRY,
            ),
        )
        .unwrap();
        let actions = reg.reevaluate_all();
        RendererLeaseRegistry::enforce_actions(&actions, |jail, _, _, _| terminated.push(jail.to_string()));
        assert_eq!(terminated, vec!["jail-a"]);
        assert!(matches!(
            reg.generation_state(guard_a.generation_id()),
            Some(WorkerAuthorityState::Terminated { .. })
        ));
        // Terminated generation cannot derive new output leases.
        assert!(guard_a.derive_output_lease().is_err());
        assert_eq!(
            reg.generation_state(guard_b.generation_id()),
            Some(WorkerAuthorityState::Authorized)
        );
        guard_a.retire().unwrap();

        // 3. Corrupt authority snapshot -> fail closed to Terminate for running B AND refuse new launches.
        let auth_path = w.state.join("renderer-authorities").join(format!("{NS}.toml"));
        fs::write(&auth_path, b"not = [valid toml").unwrap();
        let b_action = guard_b.evaluate();
        assert!(
            matches!(b_action, WorkerAction::Terminate { ref jail_name, .. } if jail_name == "jail-b"),
            "corrupt authority must fail closed to Terminate, got {b_action:?}"
        );
        assert!(
            reg.admit_installed_if_declared(APP_B, "jail-b-new", &w.manifest(APP_B), &w.trust)
                .is_err()
        );

        // 4. Missing authority snapshot -> fail closed to Terminate too.
        fs::remove_file(&auth_path).unwrap();
        assert!(matches!(
            guard_b.evaluate(),
            WorkerAction::Terminate { ref jail_name, .. } if jail_name == "jail-b"
        ));
        guard_b.retire().unwrap();
        assert_eq!(w.lease_count(), 0);
    }

    #[test]
    fn non_renderer_manifest_skips_lease_acquisition() {
        let w = World::new();
        w.install("com.studio.plain", "1", None, None);
        let reg = Arc::new(RendererLeaseRegistry::new(&w.root, &w.state));
        let got = reg
            .admit_installed_if_declared(
                "com.studio.plain",
                "jail-plain",
                &w.manifest("com.studio.plain"),
                &w.trust,
            )
            .unwrap();
        assert!(got.is_none());
        assert_eq!(reg.active_generation_count(), 0);
        assert_eq!(w.lease_count(), 0);
    }

    #[test]
    fn expired_authority_fails_closed_for_active_worker_and_new_launch() {
        let w = World::new();
        let pkg_k = key(10);
        let grant_k = key(11);
        let pub_hex = publisher_hex(&w.plat);
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
        )
        .unwrap();

        let bytes = b"expiring-authority-bundle";
        w.install(NS, "1", None, Some(bytes));
        let (dep_a, _) = signed_dep(RendererMode::Shared, NS, bytes, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        w.install(APP_A, "1", Some(&dep_a), None);

        let reg = Arc::new(RendererLeaseRegistry::new(&w.root, &w.state));
        let guard = reg
            .admit_installed_if_declared(APP_A, "jail-exp", &w.manifest(APP_A), &w.trust)
            .unwrap()
            .unwrap();
        assert_eq!(guard.evaluate(), WorkerAction::KeepRunning);

        // Overwrite snapshot with an expired timestamp (even with finish-current set):
        // an expired snapshot cannot be trusted and must fail closed to Terminate.
        let auth_path = w.state.join("renderer-authorities").join(format!("{NS}.toml"));
        fs::write(
            &auth_path,
            authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 2, "finish-current", &[], &[], 1),
        )
        .unwrap();
        assert!(matches!(
            guard.evaluate(),
            WorkerAction::Terminate { ref jail_name, ref reason, .. }
                if jail_name == "jail-exp" && reason.contains("expired")
        ));
        assert!(
            reg.admit_installed_if_declared(APP_A, "jail-exp-new", &w.manifest(APP_A), &w.trust)
                .is_err()
        );
        guard.retire().unwrap();
        assert_eq!(w.lease_count(), 0);
    }

    #[test]
    fn package_withdrawal_terminates_shared_siblings_while_title_private_continues() {
        let w = World::new();
        let pkg_k = key(12);
        let grant_k = key(13);
        let pub_hex = publisher_hex(&w.plat);
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
        )
        .unwrap();

        let shared_bytes = b"shared-pkg-for-withdrawal";
        let shared_digest = opifex::content::hex(&Sha256::digest(shared_bytes));
        w.install(NS, "1", None, Some(shared_bytes));
        let (dep_a, _) = signed_dep(RendererMode::Shared, NS, shared_bytes, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        let (dep_b, _) = signed_dep(RendererMode::Shared, NS, shared_bytes, &pkg_k, Some(&grant_k), &pub_hex, APP_B);
        w.install(APP_A, "1", Some(&dep_a), None);
        w.install(APP_B, "1", Some(&dep_b), None);

        let priv_bytes = b"title-private-artifact";
        let app_c = "com.studio.game.priv";
        let (dep_c, _) = signed_dep(RendererMode::TitlePrivate, "com.studio.priv", priv_bytes, &pkg_k, None, &pub_hex, app_c);
        w.install(app_c, "1", Some(&dep_c), Some(priv_bytes));

        let reg = Arc::new(RendererLeaseRegistry::new(&w.root, &w.state));
        let ga = reg.admit_installed_if_declared(APP_A, "jail-a", &w.manifest(APP_A), &w.trust).unwrap().unwrap();
        let gb = reg.admit_installed_if_declared(APP_B, "jail-b", &w.manifest(APP_B), &w.trust).unwrap().unwrap();
        let gc = reg.admit_installed_if_declared(app_c, "jail-c", &w.manifest(app_c), &w.trust).unwrap().unwrap();

        // Withdraw package digest under terminate-running.
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(
                NS,
                VENDOR,
                &[&pkg_k],
                &[&grant_k],
                2,
                "terminate-running",
                &[],
                &[shared_digest],
                EXPIRY,
            ),
        )
        .unwrap();

        // Scoped reevaluate_app(APP_A) hits only A; B stays untouched until re-evaluated.
        let a_actions = reg.reevaluate_app(APP_A);
        assert_eq!(a_actions.len(), 1);
        assert!(matches!(a_actions[0], WorkerAction::Terminate { ref jail_name, .. } if jail_name == "jail-a"));
        assert_eq!(reg.generation_state(gb.generation_id()), Some(WorkerAuthorityState::Authorized));

        // Global reevaluate_all terminates B too, while TitlePrivate C continues.
        let all_actions = reg.reevaluate_all();
        let mut killed = Vec::new();
        RendererLeaseRegistry::enforce_actions(&all_actions, |jail, _, _, _| killed.push(jail.to_string()));
        killed.sort();
        assert_eq!(killed, vec!["jail-a", "jail-b"]);
        assert_eq!(gc.evaluate(), WorkerAction::KeepRunning);

        ga.retire().unwrap();
        gb.retire().unwrap();
        gc.retire().unwrap();
        assert_eq!(w.lease_count(), 0);
    }

    #[test]
    fn output_lease_cap_and_missing_revision_marker_fail_closed() {
        let w = World::new();
        let pkg_k = key(14);
        let grant_k = key(15);
        let pub_hex = publisher_hex(&w.plat);
        renderer::install_authority(
            &w.state,
            NS,
            &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
        )
        .unwrap();

        let bytes = b"bounded-output-lease-artifact";
        w.install(NS, "1", None, Some(bytes));
        let (dep_a, _) = signed_dep(RendererMode::Shared, NS, bytes, &pkg_k, Some(&grant_k), &pub_hex, APP_A);
        w.install(APP_A, "1", Some(&dep_a), None);

        let reg = Arc::new(RendererLeaseRegistry::new(&w.root, &w.state));
        let guard = reg
            .admit_installed_if_declared(APP_A, "jail-cap", &w.manifest(APP_A), &w.trust)
            .unwrap()
            .unwrap();
        let mut outputs = Vec::new();
        for _ in 0..MAX_OUTPUT_LEASES_PER_GEN {
            outputs.push(guard.derive_output_lease().unwrap());
        }
        assert!(
            guard.derive_output_lease().is_err(),
            "per-generation output lease cap must fail closed"
        );
        // Retiring/dropping an earlier output lease frees a concurrent slot.
        outputs.pop().unwrap().retire().unwrap();
        let replacement = guard.derive_output_lease().unwrap();
        assert!(guard.derive_output_lease().is_err());
        drop(replacement);
        drop(outputs);
        guard.retire().unwrap();
        assert_eq!(w.lease_count(), 0);

        // Invalid/path-traversal app_id is refused fail-closed before touching the filesystem.
        assert!(
            reg.admit_installed_if_declared("../escape", "jail-bad", &w.manifest(APP_A), &w.trust)
                .is_err()
        );

        // Removing the Opifex revision marker must refuse launch fail-closed with zero leases acquired.
        fs::remove_file(w.root.join("apps").join(APP_A).join(opifex::revision::MARKER)).unwrap();
        assert!(
            reg.admit_installed_if_declared(APP_A, "jail-nomark", &w.manifest(APP_A), &w.trust)
                .is_err()
        );
        assert_eq!(reg.active_generation_count(), 0);
        assert_eq!(w.lease_count(), 0);
    }
}
