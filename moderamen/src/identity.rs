//! Authoritative identity & jail resolution (`docs/spec/game-mode.md` §§2.2, 3, 11).
//!
//! `forum-wm` supplies only `focused_uid`. `moderamend` resolves:
//! - `(owner, persona, jail_name, jail_gen, worker_jails[])` from `portcullisd`/`jaild`'s
//!   read-only instance snapshot (never bare recyclable `jid`), and
//! - same-`owner` `companion_uids[]` from `choragusd` (double-filtered against the
//!   authoritative launch registry / snapshot so cross-user leakage is impossible).

use std::collections::BTreeSet;
use std::fmt;
use std::io;

use portcullis_peer::AppRegistry;
use serde::{Deserialize, Serialize};

use crate::auth::WmPeer;
use crate::proto::{
    valid_jail_name, valid_jail_ref, valid_owner, ActivationSource, FocusLease, JailRef,
    Tier2NotificationAllow, WmLeaseRequest, DEFAULT_DOWNSTREAM_TTL_MS, MAX_BACKGROUND_JAILS,
    MAX_COMPANIONS_PER_LEASE, MAX_PERSONA_LEN, MAX_WORKERS_PER_LEASE,
};

/// Tier S1 system control-plane jail names that MUST NEVER be lowered to Tier U2.
///
/// Even if a snapshot omits `tier_s1`, `moderamend` refuses to place any of these
/// jails in `background_jails` or accept them as a Game Mode target.
const PROTECTED_S1_JAILS: &[&str] = &[
    "atrium-jaild",
    "atrium-portcullisd",
    "atrium-ostiarius",
    "atrium-castellumd",
    "atrium-dispensatord",
    "atrium-arcad",
    "atrium-sigillumd",
    "atrium-net",
    "atrium-cryptad",
    "atrium-vinculumd",
    "atrium-choragusd",
    "atrium-lyrad",
    "atrium-curiad",
    "atrium-praecod",
    "atrium-memoryd",
    "atrium-memfed",
    "atrium-scriniumd",
    "atrium-tabulad",
    "atrium-tactusd",
    "atrium-frescod",
    "atrium-moderamend",
    "app-org-atrium-forum-wm",
    "app-org-atrium-vestibulum",
    "app-org-atrium-forum-bar",
    "app-org-atrium-forum-dock",
];

/// One running jail instance from `portcullisd` / `jaild`'s read-only snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JailInstanceInfo {
    pub uid: u32,
    pub owner: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub persona: Option<String>,
    pub jail_name: String,
    pub jail_gen: u64,
    #[serde(default)]
    pub worker_jails: Vec<JailRef>,
    /// True for Tier S1 system control-plane jails (never deprioritized).
    #[serde(default)]
    pub tier_s1: bool,
    /// True for explicit unattended batch workers (`opifexd` sync/AOT, `fabrica`
    /// builds, Tessera scrub) eligible for Tier U2 throttling during Game Mode.
    #[serde(default)]
    pub batch_worker: bool,
    /// True when the app's manifest declares `category = "game"` or
    /// `[performance].profile = "interactive-realtime"`.
    #[serde(default)]
    pub interactive_realtime: bool,
}

/// Authoritative read-only snapshot of active jails keyed by `(jail_name, jail_gen)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemSnapshot {
    #[serde(default)]
    pub instances: Vec<JailInstanceInfo>,
}

/// Trait abstracting authoritative system identity lookups (`portcullisd`/`jaild`
/// snapshot and `choragusd` active audio stream UIDs) for production and tests.
pub trait IdentityProvider {
    /// Fetch the current read-only jail instance snapshot.
    fn snapshot(&self) -> io::Result<SystemSnapshot>;

    /// Query `choragusd` for UIDs holding active audio streams for `owner`.
    fn active_audio_uids(&self, owner: &str) -> io::Result<Vec<u32>>;
}

/// Failure resolving a `WmLeaseRequest` against authoritative state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    SnapshotUnavailable(String),
    UnknownFocusedUid(u32),
    OwnerMismatch { peer_owner: String, target_owner: String },
    ProtectedTarget(String),
    InvalidJailIdentity,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SnapshotUnavailable(e) => write!(f, "identity snapshot unavailable: {e}"),
            Self::UnknownFocusedUid(uid) => write!(f, "focused_uid {uid} has no active jail"),
            Self::OwnerMismatch {
                peer_owner,
                target_owner,
            } => write!(
                f,
                "focused jail owner {target_owner:?} does not match seat owner {peer_owner:?}"
            ),
            Self::ProtectedTarget(name) => write!(f, "cannot target Tier S1 jail {name:?}"),
            Self::InvalidJailIdentity => write!(f, "invalid jail identity token in snapshot"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// Returns `true` if `jail_name` names a protected Tier S1 control-plane jail.
pub fn is_protected_s1_name(jail_name: &str) -> bool {
    PROTECTED_S1_JAILS.contains(&jail_name)
        || jail_name.starts_with("app-org-atrium-forum-wm")
        || jail_name.starts_with("app-org-atrium-vestibulum")
        || jail_name.starts_with("app-org-atrium-forum-bar")
        || jail_name.starts_with("app-org-atrium-forum-dock")
        || jail_name.starts_with("atrium-aura-")
        || jail_name.starts_with("system-arca-")
        || jail_name.starts_with("system-crypta-")
        || jail_name.starts_with("atrium-sigillum-")
        || jail_name.starts_with("atrium-vinculum-")
}

/// Returns `true` if `jail_name` or `tier_s1` marks a protected Tier S1 jail.
pub fn is_protected_s1(inst: &JailInstanceInfo) -> bool {
    inst.tier_s1 || is_protected_s1_name(&inst.jail_name)
}

/// Returns `true` if `inst` is a protected Tier S1 jail or declared session
/// component (`peer.uid` or `registry.is_session(inst.uid)`).
fn is_protected_instance(
    inst: &JailInstanceInfo,
    peer: &WmPeer,
    registry: &AppRegistry,
) -> bool {
    is_protected_s1(inst) || inst.uid == peer.uid || registry.is_session(inst.uid)
}

/// Validate an optional persona token from the snapshot.
fn valid_optional_persona(persona: &Option<String>) -> bool {
    match persona {
        None => true,
        Some(p) => !p.is_empty() && p.len() <= MAX_PERSONA_LEN && portcullis_peer::valid_persona(p),
    }
}

/// Resolve user-pinned `keep_responsive = true` `app_id`s from Curia's
/// `game-mode.toml` into active same-`owner` UIDs via `snapshot` and `registry`.
pub fn resolve_keep_responsive_uids(
    owner: &str,
    keep_app_ids: &[String],
    snapshot: &SystemSnapshot,
    registry: &AppRegistry,
    exclude_uid: u32,
) -> Vec<u32> {
    if keep_app_ids.is_empty() {
        return Vec::new();
    }
    let want: BTreeSet<&str> = keep_app_ids.iter().map(String::as_str).collect();
    let mut uids = Vec::new();
    let mut seen = BTreeSet::new();

    for inst in &snapshot.instances {
        if uids.len() >= MAX_COMPANIONS_PER_LEASE {
            break;
        }
        if inst.uid == 0
            || inst.uid == exclude_uid
            || inst.owner != owner
            || is_protected_s1(inst)
            || registry.is_session(inst.uid)
        {
            continue;
        }
        let matches_app = (!inst.app_id.is_empty() && want.contains(inst.app_id.as_str()))
            || registry
                .resolve(inst.uid)
                .is_some_and(|(u, a)| u == owner && want.contains(a));
        if matches_app && seen.insert(inst.uid) {
            uids.push(inst.uid);
        }
    }

    for uid in registry.user_uids(owner) {
        if uids.len() >= MAX_COMPANIONS_PER_LEASE {
            break;
        }
        if uid == 0 || uid == exclude_uid || registry.is_session(uid) {
            continue;
        }
        if let Some((reg_owner, app_id)) = registry.resolve(uid) {
            if reg_owner == owner && want.contains(app_id) && seen.insert(uid) {
                uids.push(uid);
            }
        }
    }

    uids
}

/// Decide whether an instance is admitted as a Tier U1 companion.
///
/// Enforces same-owner isolation, Tier S1 / session exclusion, and exclusion of
/// competing `interactive_realtime` apps unless explicitly pinned via Curia's
/// `keep_responsive` list.
pub fn may_admit_companion(
    same_owner: bool,
    is_protected: bool,
    interactive_realtime: bool,
    curia_pinned: bool,
) -> bool {
    same_owner && !is_protected && (curia_pinned || !interactive_realtime)
}

/// Decide whether a non-protected jail belongs in Tier U2 `background_jails`.
pub fn should_throttle_background(
    is_protected: bool,
    same_owner: bool,
    throttle_other_users: bool,
    batch_worker: bool,
    in_u0_or_u1: bool,
) -> bool {
    !is_protected && !in_u0_or_u1 && (same_owner || throttle_other_users || batch_worker)
}

/// Resolve a validated `WmLeaseRequest` against the authoritative `SystemSnapshot`,
/// `choragusd` active audio UIDs, and `AppRegistry`.
///
/// Enforces:
/// - `focused_uid` exists in `snapshot`, is non-S1, and belongs to `peer.owner`.
/// - `(jail_name, jail_gen)` and `worker_jails[]` are validated and bounded.
/// - `companion_uids[]` from `choragusd` (plus `curia_companion_uids`) are strictly
///   filtered to `owner == peer.owner` via `registry` / `snapshot` (zero cross-user leakage).
/// - `background_jails[]` (Tier U2) excludes Tier S1, `game_jail`, `worker_jails`,
///   `companion_jails`, and other users' jails (unless `throttle_other_users` is true,
///   except explicit `batch_worker` jails).
pub fn resolve_focus_lease(
    peer: &WmPeer,
    req: &WmLeaseRequest,
    snapshot: &SystemSnapshot,
    choragus_uids: &[u32],
    curia_companion_uids: &[u32],
    registry: &AppRegistry,
    throttle_other_users: bool,
) -> Result<FocusLease, ResolveError> {
    let focused = snapshot
        .instances
        .iter()
        .find(|inst| inst.uid == req.focused_uid)
        .ok_or(ResolveError::UnknownFocusedUid(req.focused_uid))?;

    if !valid_owner(&focused.owner)
        || !valid_jail_name(&focused.jail_name)
        || focused.jail_gen == 0
        || !valid_optional_persona(&focused.persona)
    {
        return Err(ResolveError::InvalidJailIdentity);
    }

    if focused.owner != peer.owner {
        return Err(ResolveError::OwnerMismatch {
            peer_owner: peer.owner.clone(),
            target_owner: focused.owner.clone(),
        });
    }

    if is_protected_instance(focused, peer, registry) {
        return Err(ResolveError::ProtectedTarget(focused.jail_name.clone()));
    }

    let game_jail: JailRef = (focused.jail_name.clone(), focused.jail_gen);

    let mut worker_jails = Vec::new();
    let mut u0_set: BTreeSet<JailRef> = BTreeSet::new();
    u0_set.insert(game_jail.clone());

    for w in &focused.worker_jails {
        if worker_jails.len() >= MAX_WORKERS_PER_LEASE {
            break;
        }
        if valid_jail_ref(w) && !is_protected_s1_name(&w.0) && u0_set.insert(w.clone()) {
            worker_jails.push(w.clone());
        }
    }

    // Filter companion UIDs strictly to `peer.owner`, checking both registry and snapshot.
    // Preserves `[choragus_uids..., curia_companion_uids...]` ordering while ensuring
    // automatic `choragusd` entries never promote an unfocused `interactive_realtime`
    // app unless it is also explicitly pinned in `curia_companion_uids`.
    let curia_set: BTreeSet<u32> = curia_companion_uids.iter().copied().collect();
    let mut companion_uids = Vec::new();
    let mut seen_uids: BTreeSet<u32> = BTreeSet::new();
    for &cuid in choragus_uids.iter().chain(curia_companion_uids.iter()) {
        if companion_uids.len() >= MAX_COMPANIONS_PER_LEASE {
            break;
        }
        if cuid == req.focused_uid || cuid == 0 || seen_uids.contains(&cuid) {
            continue;
        }
        let snap_match = snapshot.instances.iter().find(|inst| inst.uid == cuid);
        let allowed = match snap_match {
            Some(inst) => may_admit_companion(
                inst.owner == peer.owner,
                is_protected_instance(inst, peer, registry),
                inst.interactive_realtime,
                curia_set.contains(&cuid),
            ),
            None => registry
                .resolve(cuid)
                .is_some_and(|(u, _)| u == peer.owner)
                && cuid != peer.uid
                && !registry.is_session(cuid),
        };
        if allowed && seen_uids.insert(cuid) {
            companion_uids.push(cuid);
        }
    }

    let mut companion_jails = Vec::new();
    let mut u1_set: BTreeSet<JailRef> = BTreeSet::new();
    for inst in &snapshot.instances {
        if companion_jails.len() >= MAX_COMPANIONS_PER_LEASE {
            break;
        }
        if !companion_uids.contains(&inst.uid) {
            continue;
        }
        if inst.owner != peer.owner || is_protected_instance(inst, peer, registry) {
            continue;
        }
        let jref = (inst.jail_name.clone(), inst.jail_gen);
        if valid_jail_ref(&jref) && !u0_set.contains(&jref) && u1_set.insert(jref.clone()) {
            companion_jails.push(jref);
        }
    }

    let mut background_jails = Vec::new();
    let mut u2_set: BTreeSet<JailRef> = BTreeSet::new();
    for inst in &snapshot.instances {
        if background_jails.len() >= MAX_BACKGROUND_JAILS {
            break;
        }
        let jref = (inst.jail_name.clone(), inst.jail_gen);
        let in_u0_or_u1 = u0_set.contains(&jref) || u1_set.contains(&jref);
        if !should_throttle_background(
            is_protected_instance(inst, peer, registry),
            inst.owner == peer.owner,
            throttle_other_users,
            inst.batch_worker,
            in_u0_or_u1,
        ) || !valid_jail_ref(&jref)
        {
            continue;
        }
        if u2_set.insert(jref.clone()) {
            background_jails.push(jref);
        }
    }

    let period_us = if req.target_period_us == 0 {
        16_667
    } else {
        req.target_period_us
    };

    let mut worker_uids = Vec::new();
    let mut seen_worker_uids = BTreeSet::new();
    for inst in &snapshot.instances {
        if worker_uids.len() >= MAX_WORKERS_PER_LEASE {
            break;
        }
        if inst.owner != peer.owner || is_protected_instance(inst, peer, registry) {
            continue;
        }
        let jref = (inst.jail_name.clone(), inst.jail_gen);
        if worker_jails.contains(&jref) && inst.uid != 0 && seen_worker_uids.insert(inst.uid) {
            worker_uids.push(inst.uid);
        }
    }

    Ok(FocusLease {
        lease_id: req.lease_id,
        owner: peer.owner.clone(),
        persona: focused.persona.clone(),
        focused_uid: req.focused_uid,
        game_jail,
        worker_jails,
        worker_uids,
        companion_uids,
        companion_jails,
        background_jails,
        tier2_allow: Vec::new(),
        background_io_shaping: true,
        background_net_shaping: true,
        surface_id: req.surface_id,
        output_id: req.output_id,
        profile: req.profile,
        target_period_us: period_us,
        activated_by: req.activated_by,
        ttl_ms: DEFAULT_DOWNSTREAM_TTL_MS,
    })
}

/// Populate Tier 2 notification allowlist and shaping toggles on a resolved
/// `FocusLease` from the owner's Curia `game-mode.toml`.
pub fn apply_user_config_to_lease(
    lease: &mut FocusLease,
    user_cfg: &crate::user_config::UserGameModeConfig,
) {
    lease.tier2_allow = user_cfg
        .allowed_notifications()
        .into_iter()
        .map(|(app_id, chime_only)| Tier2NotificationAllow { app_id, chime_only })
        .collect();
    lease.background_io_shaping = user_cfg.background_io_shaping;
    lease.background_net_shaping = user_cfg.background_net_shaping;
}

/// Helper for checking whether an activation source is allowed to elevate posture
/// under battery saver policy (`docs/spec/game-mode.md` §4.4).
pub fn may_elevate_power_posture(source: ActivationSource, power_policy: i32) -> bool {
    match source {
        ActivationSource::Auto => power_policy > 2,
        ActivationSource::Manual => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::LeaseProfile;

    #[test]
    fn resolve_focus_lease_excludes_protected_s1_from_worker_jails() {
        let reg = AppRegistry::parse("50001 alice org.atrium.forum-wm session\n50010 alice org.atrium.game\n");
        let snap = SystemSnapshot {
            instances: vec![JailInstanceInfo {
                uid: 50_010,
                owner: "alice".into(),
                app_id: "org.atrium.game".into(),
                persona: None,
                jail_name: "app-org-atrium-game".into(),
                jail_gen: 101,
                worker_jails: vec![
                    ("worker-game-physics".into(), 102),
                    ("atrium-frescod".into(), 1),
                    ("app-org-atrium-forum-wm--alice".into(), 2),
                ],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            }],
        };
        let peer = WmPeer {
            uid: 50_001,
            owner: "alice".into(),
            app_id: crate::proto::FORUM_WM_APP_ID.into(),
        };
        let req = WmLeaseRequest {
            lease_id: 1,
            focused_uid: 50_010,
            surface_id: 1,
            output_id: 1,
            profile: LeaseProfile::InteractiveRealtime,
            target_period_us: 8_333,
            activated_by: ActivationSource::Auto,
        };
        let lease = resolve_focus_lease(&peer, &req, &snap, &[], &[], &reg, false).unwrap();
        assert_eq!(lease.worker_jails, vec![("worker-game-physics".into(), 102)]);
        assert!(!lease.worker_jails.iter().any(|(n, _)| is_protected_s1_name(n)));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::laminar_ctl::{
        LAMINAR_WEIGHT_TIER_S1, LAMINAR_WEIGHT_TIER_U0, LAMINAR_WEIGHT_TIER_U1,
        LAMINAR_WEIGHT_TIER_U2,
    };

    #[kani::proof]
    fn prove_tier_policy_and_companion_exclusion_invariants() {
        // Tier weight hierarchy: S1 > U0 > U1 > U2 > 0.
        assert!(LAMINAR_WEIGHT_TIER_S1 > LAMINAR_WEIGHT_TIER_U0);
        assert!(LAMINAR_WEIGHT_TIER_U0 > LAMINAR_WEIGHT_TIER_U1);
        assert!(LAMINAR_WEIGHT_TIER_U1 > LAMINAR_WEIGHT_TIER_U2);
        assert!(LAMINAR_WEIGHT_TIER_U2 > 0);

        // Battery Saver elevation policy: Auto requires power_policy > 2; Manual always allowed.
        let policy: i32 = kani::any();
        assert_eq!(may_elevate_power_posture(ActivationSource::Auto, policy), policy > 2);
        assert!(may_elevate_power_posture(ActivationSource::Manual, policy));

        // Companion admission vs keep_responsive vs interactive_realtime exclusion.
        let same_owner: bool = kani::any();
        let protected: bool = kani::any();
        let interactive_realtime: bool = kani::any();
        let curia_pinned: bool = kani::any();
        let admitted = may_admit_companion(same_owner, protected, interactive_realtime, curia_pinned);
        if !same_owner || protected {
            assert!(!admitted);
        }
        if interactive_realtime && !curia_pinned {
            assert!(!admitted);
        }
        if same_owner && !protected && curia_pinned {
            assert!(admitted);
        }

        // Background Tier U2 throttling never admits protected S1 or U0/U1 jails,
        // and never throttles other users unless throttle_other_users or batch_worker.
        let throttle_other_users: bool = kani::any();
        let batch_worker: bool = kani::any();
        let in_u0_or_u1: bool = kani::any();
        let bg = should_throttle_background(
            protected,
            same_owner,
            throttle_other_users,
            batch_worker,
            in_u0_or_u1,
        );
        if protected || in_u0_or_u1 {
            assert!(!bg);
        }
        if !same_owner && !throttle_other_users && !batch_worker {
            assert!(!bg);
        }
    }

    #[kani::proof]
    #[kani::unwind(28)]
    fn prove_protected_s1_names_recognized() {
        let pick: u8 = kani::any();
        let name = match pick % 3 {
            0 => "atrium-frescod",
            1 => "app-org-atrium-forum-wm--alice",
            _ => "system-arca-alice",
        };
        assert!(is_protected_s1_name(name));
        assert!(!is_protected_s1_name("app-org-atrium-game"));
    }
}
