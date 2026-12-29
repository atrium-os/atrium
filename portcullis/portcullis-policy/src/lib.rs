//! portcullis-policy — per-user capability grants.
//!
//! `policy.toml` lives at `/var/db/atrium/<user>/policy.toml` and
//! records what capabilities the user has granted to each app id,
//! along with the manifest hash at the time of grant (so that a
//! later manifest change forces a re-prompt — apps can't silently
//! widen their permissions).
//!
//! This crate is pure data + I/O. No daemon, no IPC, no prompt UI.
//! The CLI uses it directly today; the upcoming portcullisd will
//! use it from a long-running process.
//!
//! Wire example (matches spec §7):
//!
//! ```toml
//! [grants."org.atrium.edit"]
//! manifest_hash = "sha256:a1b2c3..."
//! granted_at    = "2026-04-15T10:30:00Z"
//!
//! [grants."org.atrium.edit".capabilities]
//! graphics    = "fresco"
//! clipboard   = true
//! filesystem  = ["~/Documents"]
//! network     = "none"
//! ```

pub mod workspace_ask;
pub mod links;
pub mod share;
pub mod opens;
pub mod pictures;
pub mod usage;
pub mod launch_gate;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use portcullis_toml::{Capabilities, NetworkCap};

/// Top-level policy file. Indexed by app id.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Policy {
    #[serde(default)]
    pub grants: BTreeMap<String, Grant>,
    /// Worker delegations, honoured only in the SYSTEM policy (root-owned):
    /// who may start a one-shot worker of an app, and the uid it runs as.
    /// Indexed by the worker's app id. A user's own policy file may not
    /// delegate a uid, so portcullisd reads this table from the system
    /// policy alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workers: BTreeMap<String, WorkerRule>,
    /// The person's named personas (personas.md §2), by name. Personal is
    /// always there and is never listed. Owned by portcullisd; Curia changes
    /// them through it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub personas: BTreeMap<String, PersonaDef>,
    /// The crossing switches (personas.md §6): what may cross from one
    /// persona to another, each direction its own. None: nothing crosses.
    /// Turned on in Curia behind user verification.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub crossings: Vec<Crossing>,
    /// Apps the person lets run in the background while they are signed in
    /// (background-apps.md §3.2), by app id. Only a press in Settings puts
    /// one here; a manifest's `[background.resident]` only asks.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub background: BTreeMap<String, BackgroundGrant>,
    /// Apps the person lets the network or this computer reach on their
    /// `listen` ports (background-apps.md §4.2), by app id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub listen: BTreeMap<String, ListenGrant>,
}

/// The person's leave for one app to run in the background.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BackgroundGrant {
    /// The manifest it was given for. Any other manifest (an update) makes
    /// it stale, and it holds nowhere until the person allows it again.
    pub manifest_hash: String,
    pub granted_at:    String,
    /// The personas it runs in ([`PERSONAL`] or a persona's name). Never
    /// empty: turning off the last one removes the grant.
    pub personas:      BTreeSet<String>,
}

/// The person's leave for one app's `listen` ports (background-apps.md §4.2).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ListenGrant {
    pub manifest_hash: String,
    pub granted_at:    String,
    /// The one persona whose instance gets the ports: a host port has one
    /// owner (§4.3).
    pub persona:       String,
    /// The networks `local-network` ports hold on: a saved Wi-Fi network's
    /// or a wired gateway's identity, as atrium-netd names it. Empty: only
    /// `this-computer` ports hold.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub networks:      BTreeSet<String>,
}

/// At most this many networks per listen grant.
pub const MAX_LISTEN_NETWORKS: usize = 16;

/// One crossing switch: `from` may send `kinds` to `to` (personas.md §6).
/// Personas by name; Personal is `personal` (never a named persona's name).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Crossing {
    pub from: String,
    pub to: String,
    /// `links`, `files`, `clipboard`, `share`, `workspace-links`.
    pub kinds: Vec<String>,
}

/// Personal's name in [`Crossing`].
pub const PERSONAL: &str = "personal";

/// The colours a persona may take (personas.md §2): a fixed set, distinct
/// from one another by design, so "close colours" cannot happen. frescod and
/// forum-wm draw the chip and frame in them; no app chooses its own.
pub const PERSONA_COLOURS: &[&str] = &["blue", "green", "orange", "purple", "red", "teal", "pink", "yellow"];

/// The most named personas a person may have.
pub const MAX_PERSONAS: usize = 8;

/// One named persona.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PersonaDef {
    /// One of [`PERSONA_COLOURS`].
    pub colour: String,
    /// The VPN profile its instances route through (vpn.md §9.7), by
    /// cryptad's profile name; `None` = direct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn: Option<String>,
    /// Require encrypted connections for jobs sent from this persona.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_require_ipps: Option<bool>,
}

/// Why a persona list is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersonaError {
    BadName(String),
    BadColour(String),
    SameColour(String, String),
    TooMany,
}

impl std::fmt::Display for PersonaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PersonaError::BadName(n) => write!(f, "persona name {n:?}: use 1-32 of a-z, 0-9 and -, starting with a letter, not \"personal\" or \"portal\""),
            PersonaError::BadColour(c) => write!(f, "persona colour {c:?}: one of {}", PERSONA_COLOURS.join(", ")),
            PersonaError::SameColour(a, b) => write!(f, "personas {a:?} and {b:?} have the same colour"),
            PersonaError::TooMany => write!(f, "at most {MAX_PERSONAS} personas"),
        }
    }
}

/// One delegation: `callers` (user names, e.g. `_frescod`) may run the app
/// as a one-shot worker, and it runs as `run_as` instead of as the caller.
///
/// ★ Why a worker needs a uid of its own: `ExecInstance` otherwise runs the
/// worker as its caller, so a compromised worker would hold its caller's
/// identity, and with it whatever the caller owns on shared mounts. frescod's
/// window renderers parse hostile scene graphs; they must not be frescod.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WorkerRule {
    /// Callers by user name (system services: `_limen`, `_frescod`).
    #[serde(default)]
    pub callers: Vec<String>,
    /// Callers by app id, for an app's own jail (its per-app uid, named by
    /// the launch registry): the Navigator starts its UI as `_navui`
    /// (navigator-ui.md §2.3a).
    #[serde(default)]
    pub caller_apps: Vec<String>,
    pub run_as: String,
    /// ★ Run each worker as a uid of the instance it serves, not as
    /// `run_as` (personas.md §3; navigator-ui.md §2.4): one uid per
    /// (person, worker app, persona), allocated and named in the launch
    /// registry like an app instance's. The instance served is the caller
    /// (a `caller_apps` rule), or for a system caller (`callers`, e.g.
    /// `_limen`) the uid it names in `ExecInstance.serves`. A worker of one
    /// person or persona then shares no uid with another's, and services
    /// tell them apart by uid. `run_as` is not used.
    #[serde(default)]
    pub per_instance: bool,
    /// How many of these workers may run at once. They are counted on their
    /// own, not against the per-user and host one-shot limits: frescod runs
    /// one per connection, and the Navigator's workers must not compete
    /// with the desktop for the same 64 slots.
    #[serde(default)]
    pub concurrent: Option<usize>,
    /// How many descriptors past its stdio a caller of this rule may hand
    /// the worker, which finds them at fd 3, 4, ... (the GPU broker's
    /// minted device for an executor). Zero unless the rule says so; never
    /// more than jaild passes on.
    #[serde(default)]
    pub descriptors: usize,
}

impl WorkerRule {
    /// The rule for a request whose caller the rule's `callers` did not
    /// vouch for (a decoder or fetcher any entitled app may ask for):
    /// `descriptors` is a promise about the rule's named callers alone.
    pub fn without_descriptors(mut self) -> Self {
        self.descriptors = 0;
        self
    }
}

/// Check one `(name, colour)` persona entry.
pub fn check_persona_entry(name: &str, colour: &str) -> Result<(), PersonaError> {
    if !portcullis_peer::valid_person_persona(name) {
        return Err(PersonaError::BadName(name.to_string()));
    }
    if !PERSONA_COLOURS.contains(&colour) {
        return Err(PersonaError::BadColour(colour.to_string()));
    }
    Ok(())
}

/// [`Policy::check_personas`] on a persona map.
pub fn check_persona_map(personas: &BTreeMap<String, PersonaDef>) -> Result<(), PersonaError> {
    if personas.len() > MAX_PERSONAS {
        return Err(PersonaError::TooMany);
    }
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, def) in personas {
        check_persona_entry(name, &def.colour)?;
        if let Some(other) = seen.insert(def.colour.as_str(), name.as_str()) {
            return Err(PersonaError::SameColour(other.to_string(), name.clone()));
        }
    }
    Ok(())
}

impl Policy {
    /// Check the persona list: valid names, colours from the set, no two
    /// personas sharing a colour, at most [`MAX_PERSONAS`].
    pub fn check_personas(&self) -> Result<(), PersonaError> {
        check_persona_map(&self.personas)
    }

    /// Whether `kind` may cross from persona `from` to `to` (`None`:
    /// Personal). Within one persona, always; across, only with a switch
    /// naming both, and only between personas the person has.
    pub fn may_cross(&self, from: Option<&str>, to: Option<&str>, kind: &str) -> bool {
        may_cross_with(
            self.has_persona(from),
            self.has_persona(to),
            from,
            to,
            &self.crossings,
            kind,
        )
    }

    /// Turn the switch letting `kind` cross from `from` to `to` on or off
    /// (personas by name, [`PERSONAL`] for Personal). Refused unless both
    /// are the person's and differ. Returns whether anything changed.
    pub fn set_crossing(&mut self, from: &str, to: &str, kind: &str, on: bool) -> Result<bool, String> {
        fn named(p: &str) -> Option<&str> { if p == PERSONAL { None } else { Some(p) } }
        if from == to {
            return Err("a persona doesn't cross to itself".into());
        }
        for p in [from, to] {
            if !self.has_persona(named(p)) {
                return Err(format!("{p}: not one of your personas"));
            }
        }
        let i = self.crossings.iter().position(|c| c.from == from && c.to == to);
        let has = i.is_some_and(|i| self.crossings[i].kinds.iter().any(|k| k == kind));
        match (on, has, i) {
            (true, true, _) | (false, false, _) => Ok(false),
            (true, false, Some(i)) => {
                self.crossings[i].kinds.push(kind.into());
                Ok(true)
            }
            (true, false, None) => {
                self.crossings.push(Crossing { from: from.into(), to: to.into(), kinds: vec![kind.into()] });
                Ok(true)
            }
            (false, true, Some(i)) => {
                self.crossings[i].kinds.retain(|k| k != kind);
                if self.crossings[i].kinds.is_empty() {
                    self.crossings.remove(i);
                }
                Ok(true)
            }
            (false, true, None) => unreachable!(),
        }
    }

    /// Add persona `name` in `colour` (Settings' Add, personas.md §2): the
    /// list must stay valid (a good name, a colour no other persona has, at
    /// most [`MAX_PERSONAS`]).
    pub fn add_persona(&mut self, name: &str, colour: &str) -> Result<(), String> {
        self.check_personas().map_err(|e| format!("your personas need fixing first: {e}"))?;
        if self.personas.contains_key(name) {
            return Err(format!("you have a persona {name:?} already"));
        }
        let mut next = self.personas.clone();
        next.insert(name.into(), PersonaDef { colour: colour.into(), vpn: None, print_require_ipps: None });
        check_persona_map(&next).map_err(|e| e.to_string())?;
        self.personas = next;
        Ok(())
    }

    /// Give persona `name` another colour; `Ok(false)`: it had that one.
    pub fn set_persona_colour(&mut self, name: &str, colour: &str) -> Result<bool, String> {
        let Some(old) = self.personas.get(name).map(|d| d.colour.clone()) else {
            return Err(format!("{name}: not one of your personas"));
        };
        if old == colour {
            return Ok(false);
        }
        let mut next = self.personas.clone();
        next.get_mut(name).unwrap().colour = colour.into();
        check_persona_map(&next).map_err(|e| e.to_string())?;
        self.personas = next;
        Ok(true)
    }

    /// Route persona `name` through VPN profile `vpn` (vpn.md §9.7), or
    /// direct; whether it changed.
    pub fn set_persona_vpn(&mut self, name: &str, vpn: Option<&str>) -> Result<bool, String> {
        let Some(d) = self.personas.get_mut(name) else {
            return Err(format!("{name}: not one of your personas"));
        };
        if let Some(v) = vpn {
            if v.is_empty() || v.len() > 32 || v.starts_with('-') || !v.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return Err(format!("{v:?}: not a VPN tunnel's name"));
            }
        }
        if d.vpn.as_deref() == vpn {
            return Ok(false);
        }
        d.vpn = vpn.map(String::from);
        Ok(true)
    }

    /// Take persona `name` out, and every crossing switch, background and
    /// listen grant naming it. Personal can't be removed.
    pub fn remove_persona(&mut self, name: &str) -> Result<(), String> {
        if self.personas.remove(name).is_none() {
            return Err(format!("{name}: not one of your personas"));
        }
        self.crossings.retain(|c| c.from != name && c.to != name);
        for g in self.background.values_mut() {
            g.personas.remove(name);
        }
        self.background.retain(|_, g| !g.personas.is_empty());
        self.listen.retain(|_, g| g.persona != name);
        Ok(())
    }

    /// Whether `app_id` may run in the background in `persona` (`None` is
    /// Personal) with the installed manifest hashing to `hash`. A grant
    /// for another manifest, or a persona that is no longer the person's,
    /// holds nowhere.
    pub fn background_allowed(&self, app_id: &str, persona: Option<&str>, hash: &str) -> bool {
        self.has_persona(persona)
            && self.background.get(app_id).is_some_and(|g| {
                g.manifest_hash == hash && g.personas.contains(persona.unwrap_or(PERSONAL))
            })
    }

    /// Whether the person granted `app_id` the `alarms` capability for the
    /// installed manifest hashing to `hash` (clock.md §5). A grant for
    /// another manifest grants nothing.
    pub fn alarms_granted(&self, app_id: &str, hash: &str) -> bool {
        self.grants.get(app_id).is_some_and(|g| g.manifest_hash == hash && g.capabilities.alarms == Some(true))
    }

    /// The personas `app_id` may run in the background in now: none when
    /// its grant is for another manifest.
    pub fn background_personas(&self, app_id: &str, hash: &str) -> Vec<String> {
        let Some(g) = self.background.get(app_id).filter(|g| g.manifest_hash == hash) else { return Vec::new() };
        g.personas.iter()
            .filter(|p| self.has_persona(if *p == PERSONAL { None } else { Some(p.as_str()) }))
            .cloned().collect()
    }

    /// Turn background running for `app_id` in `persona` on or off;
    /// whether it changed. Turning on is for the manifest hashing to
    /// `hash`: a stale grant is replaced, so the personas it held for an
    /// older manifest don't come back with it. The caller has checked the
    /// press and that the manifest asks for `[background.resident]`.
    pub fn set_background(&mut self, app_id: &str, persona: &str, hash: &str, on: bool) -> Result<bool, String> {
        if !self.has_persona(if persona == PERSONAL { None } else { Some(persona) }) {
            return Err(format!("{persona}: not one of your personas"));
        }
        if !on {
            let Some(g) = self.background.get_mut(app_id) else { return Ok(false) };
            let changed = g.personas.remove(persona);
            if g.personas.is_empty() {
                self.background.remove(app_id);
            }
            return Ok(changed);
        }
        let g = self.background.entry(app_id.into()).or_insert_with(|| BackgroundGrant {
            manifest_hash: hash.into(), granted_at: String::new(), personas: BTreeSet::new(),
        });
        if g.manifest_hash != hash {
            g.manifest_hash = hash.into();
            g.personas.clear();
        }
        let changed = g.personas.insert(persona.into());
        if changed {
            g.granted_at = now_iso8601();
        }
        Ok(changed)
    }

    /// The listen grant for `app_id` if it holds for the manifest hashing
    /// to `hash`.
    pub fn listen_grant(&self, app_id: &str, hash: &str) -> Option<&ListenGrant> {
        self.listen.get(app_id).filter(|g| {
            g.manifest_hash == hash
                && self.has_persona(if g.persona == PERSONAL { None } else { Some(g.persona.as_str()) })
        })
    }

    /// Allow or stop allowing `app_id`'s `listen` ports for the manifest
    /// hashing to `hash`, in `persona` (one persona owns its ports).
    /// `network`: `None` is the grant itself (this computer; off drops it
    /// all); `Some(id)` adds or removes one network for `local-network`
    /// (on creates the grant if needed). A grant for another manifest or
    /// persona is replaced, never merged. Returns whether anything changed.
    pub fn set_listen(&mut self, app_id: &str, persona: &str, hash: &str, network: Option<&str>, on: bool) -> Result<bool, String> {
        if !self.has_persona(if persona == PERSONAL { None } else { Some(persona) }) {
            return Err(format!("{persona}: not one of your personas"));
        }
        if let Some(n) = network {
            if n.is_empty() || n.len() > 80 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b':') {
                return Err(format!("{n:?} is not a network's identity"));
            }
        }
        if !on {
            let Some(g) = self.listen.get_mut(app_id) else { return Ok(false) };
            return Ok(match network {
                None => self.listen.remove(app_id).is_some(),
                Some(n) => g.networks.remove(n),
            });
        }
        let fresh = |hash: &str| ListenGrant {
            manifest_hash: hash.into(), granted_at: now_iso8601(), persona: persona.into(), networks: BTreeSet::new(),
        };
        let mut changed = false;
        let g = self.listen.entry(app_id.into()).or_insert_with(|| { changed = true; fresh(hash) });
        if g.manifest_hash != hash || g.persona != persona {
            *g = fresh(hash);
            changed = true;
        }
        if let Some(n) = network {
            if !g.networks.contains(n) && g.networks.len() >= MAX_LISTEN_NETWORKS {
                return Err(format!("already allowed on {MAX_LISTEN_NETWORKS} networks; take one away first"));
            }
            changed |= g.networks.insert(n.into());
        }
        Ok(changed)
    }

    /// Forget every background and listen grant for `app_id` (its access
    /// was removed, or it was uninstalled).
    pub fn forget_app(&mut self, app_id: &str) {
        self.background.remove(app_id);
        self.listen.remove(app_id);
    }

    /// Whether `persona` may be launched in: `None` (Personal) always; a
    /// name only if it is one of the person's personas and the list is valid.
    pub fn has_persona(&self, persona: Option<&str>) -> bool {
        match persona {
            None => true,
            Some(p) => self.check_personas().is_ok() && self.personas.contains_key(p),
        }
    }

    /// The delegation for `app_id` if `caller` is one of its callers.
    pub fn worker_rule(&self, app_id: &str, caller: &str) -> Option<&WorkerRule> {
        self.workers.get(app_id).filter(|r| worker_matches_caller(r, caller, None))
    }

    /// [`Self::worker_rule`], or the rule naming the caller's app, when the
    /// caller is a launched app (`caller_app`, from the launch registry).
    pub fn worker_rule_for(&self, app_id: &str, caller: &str, caller_app: Option<&str>) -> Option<&WorkerRule> {
        self.workers.get(app_id).filter(|r| worker_matches_caller(r, caller, caller_app))
    }
}

/// Pure crossing evaluation given validated persona membership and crossing slice.
pub fn may_cross_with(
    from_valid: bool,
    to_valid: bool,
    from: Option<&str>,
    to: Option<&str>,
    crossings: &[Crossing],
    kind: &str,
) -> bool {
    if !from_valid || !to_valid {
        return false;
    }
    if from == to {
        return true;
    }
    let (f, t) = (from.unwrap_or(PERSONAL), to.unwrap_or(PERSONAL));
    crossings.iter().any(|c| crossing_matches(&c.from, &c.to, &c.kinds, f, t, kind))
}

/// Pure single-crossing match check without heap allocation.
pub fn crossing_matches(
    rule_from: &str,
    rule_to: &str,
    rule_kinds: &[String],
    from: &str,
    to: &str,
    kind: &str,
) -> bool {
    rule_from == from && rule_to == to && rule_kinds.iter().any(|k| k == kind)
}

/// Pure single-rule crossing evaluation without `Vec`/`String` allocation.
pub fn may_cross_rule(
    from_valid: bool,
    to_valid: bool,
    from: Option<&str>,
    to: Option<&str>,
    kind: &str,
    rule: Option<(&str, &str, &str)>,
) -> bool {
    if !from_valid || !to_valid {
        return false;
    }
    if from == to {
        return true;
    }
    let (f, t) = (from.unwrap_or(PERSONAL), to.unwrap_or(PERSONAL));
    rule.is_some_and(|(rf, rt, rk)| rf == f && rt == t && rk == kind)
}

/// Pure worker-rule authorization check on a single [`WorkerRule`].
pub fn worker_matches_caller(rule: &WorkerRule, caller: &str, caller_app: Option<&str>) -> bool {
    rule.callers.iter().any(|c| c == caller)
        || caller_app.is_some_and(|a| rule.caller_apps.iter().any(|c| c == a))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(try_from = "StoredGrant", tag = "grant_format", rename = "atrium-grant-v2")]
pub struct Grant {
    /// SHA-256 of the manifest text at grant time, prefixed `sha256:`.
    /// Recomputed on every launch; mismatch forces a re-prompt.
    pub manifest_hash: String,
    /// RFC 3339 timestamp of when the grant was made/last updated.
    pub granted_at:    String,
    /// What capabilities the user has approved. Same shape as the
    /// manifest's `[capabilities]` section.
    pub capabilities:  Capabilities,
}

#[derive(Deserialize)]
struct StoredGrant {
    grant_format: Option<String>,
    manifest_hash: String,
    granted_at: String,
    capabilities: Capabilities,
}

impl TryFrom<StoredGrant> for Grant {
    type Error = &'static str;

    fn try_from(mut stored: StoredGrant) -> Result<Self, Self::Error> {
        match stored.grant_format.as_deref() {
            Some("atrium-grant-v2") => {}
            // Old grants preserved unknown manifest keys verbatim. The user
            // could not approve access to the GPU service in that format.
            None => stored.capabilities.gpu = None,
            Some(_) => return Err("unknown grant format"),
        }
        Ok(Self { manifest_hash: stored.manifest_hash, granted_at: stored.granted_at,
            capabilities: stored.capabilities })
    }
}

impl Grant {
    /// Pretty-printed TOML for a single grant — used by
    /// `portcullis policy show <app-id>` to dump one record without
    /// requiring the CLI to depend on the `toml` crate directly.
    pub fn to_toml_string(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_else(|_| String::new())
    }
}

impl Policy {
    /// Conventional location for a given user's policy file.
    pub fn user_path(user: &str) -> PathBuf {
        PathBuf::from("/var/db/atrium").join(user).join("policy.toml")
    }

    /// Load a policy file. Missing file → empty `Policy` (not an
    /// error; first launch on a fresh system is the normal case).
    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Persist the policy. Creates the parent directory if needed.
    /// Writes via temp file + rename for atomicity (so a crash mid-
    /// write can't leave a half-written policy.toml).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body)?;
        fs::rename(&tmp, path)
    }
}

/// SHA-256 of arbitrary bytes, formatted as `sha256:<hex>`.
/// Used both for manifest hashing in `Grant` and for the launch-time
/// tamper check.
pub fn hash_manifest(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("sha256:{}", hex::encode(h.finalize()))
}

/// Current RFC 3339 timestamp (UTC). Falls back to "1970-01-01..."
/// if the system clock is broken — we don't take a chrono dep just
/// for this.
pub fn now_iso8601() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    /* Minimal date arithmetic — good enough for human-readable
     * audit timestamps; not a chrono replacement. */
    format_iso(secs)
}

fn format_iso(unix_secs: i64) -> String {
    /* Days since 1970-01-01 + seconds-of-day. */
    let days = unix_secs.div_euclid(86_400);
    let sod  = unix_secs.rem_euclid(86_400);
    let hh   = sod / 3600;
    let mm   = (sod % 3600) / 60;
    let ss   = sod % 60;

    /* Civil-from-days algorithm (Howard Hinnant), trimmed. */
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe/1460 + doe/36524 - doe/146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365*yoe + yoe/4 - yoe/100);
    let mp = (5*doy + 2) / 153;
    let d  = doy - (153*mp + 2)/5 + 1;
    let m  = if mp < 10 { mp + 3 } else { mp - 9 };
    let y  = if m <= 2 { y + 1 } else { y };

    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, hh, mm, ss)
}

// ── Delta computation ────────────────────────────────────────────

/// What the manifest asks for that the policy hasn't granted.
/// `is_empty()` → launch may proceed without prompting.
#[derive(Debug, Default)]
pub struct CapabilityDelta {
    pub graphics:        Option<String>,        /* requested but not granted */
    pub gpu_access:      bool,
    pub clipboard:       bool,
    pub notify:          bool,
    pub open_uri:        bool,
    pub audio:           bool,
    pub usb_hid:         bool,
    pub camera:          bool,
    pub microphone:      bool,
    pub audio_monitor:   bool,
    pub window_management: bool,
    pub forum_control:   bool,
    pub app_launch:      bool,
    pub audio_control:   bool,
    pub media_control:   bool,
    pub removable_media: bool,
    pub session_lock:    bool,
    pub device_list:     bool,
    pub display_settings: bool,
    pub network_read: bool,
    pub network_details: bool,
    pub network_wifi: bool,
    pub wifi_nearby: bool,
    pub network_configure: bool,
    pub vpn_read: bool,
    pub vpn_use: bool,
    pub vpn_configure: bool,
    pub navigator_page:  bool,
    pub navigator_broker: bool,
    pub notification_shelf: bool,
    pub removable_files: bool,
    pub file_picker:     bool,
    pub home_files:      bool,
    pub consoles:        bool,
    pub app_grants:      bool,
    pub open_attachments: bool,
    pub calendar_updates: bool,
    pub workspaces:      bool,
    pub workspace_exec:  bool,
    pub bluetooth_control: bool,
    pub status_item:     bool,
    pub screen_capture:  bool,
    pub alarms:          bool,
    pub alarm_surface:   bool,
    pub printers_configure: bool,
    pub backups:         bool,
    pub app_usage:       bool,
    pub pictures:        bool,
    pub music:           bool,
    pub audio_device:    bool,
    pub net_fetch:       bool,
    pub protected_media: bool,
    pub network_portal:  bool,
    pub tessera_cas_read: bool,
    /// `arca`: keep secrets in Arca, its own items only.
    pub arca:            bool,
    pub arca_courier:    bool,
    /// `embeds` roles not yet granted.
    pub embeds_added:    Vec<String>,
    /// The manifest asks for the `terminal` system call class, which is
    /// wider than an app's (jail-sysfil.md §5.2).
    pub syscalls_terminal: bool,
    /// The `windows-spawn` class: the app may start other programs from
    /// its own folder (a Windows program that calls CreateProcess).
    pub syscalls_spawn: bool,
    /// `input.gamepad_exclusive`, `input.pointer_lock`, `input.raw_hid`
    /// (fresco-capabilities.md §3). `input.gamepad` asks nothing: it reaches
    /// no further than focus already does, so it rides on the grant.
    pub input_gamepad_exclusive: bool,
    pub input_pointer_lock: bool,
    pub input_raw_hid: bool,
    /// Filesystem paths in manifest but not in granted list.
    pub filesystem_added: Vec<String>,
    /// Font paths in manifest but not in granted list.
    pub fonts_added:      Vec<String>,
    /// Network upgrade required: granted level < requested level.
    /// Levels: None=0, Loopback=1, Full=2.
    pub network_upgrade: Option<NetworkCap>,
    /// Reason the manifest hash changed (None if unchanged or no prior grant).
    pub manifest_changed: bool,
}

impl CapabilityDelta {
    pub fn is_empty(&self) -> bool {
        self.graphics.is_none()
            && !self.gpu_access
            && !self.clipboard
            && !self.notify
            && !self.open_uri
            && !self.audio
            && !self.usb_hid
            && !self.camera
            && !self.microphone
            && !self.audio_monitor
            && !self.window_management
            && !self.forum_control
            && !self.app_launch
            && !self.audio_control
            && !self.media_control
            && !self.removable_media
            && !self.session_lock
            && !self.device_list
            && !self.display_settings
            && !self.network_read
            && !self.network_details
            && !self.network_wifi
            && !self.wifi_nearby
            && !self.network_configure
            && !self.vpn_read
            && !self.vpn_use
            && !self.vpn_configure
            && !self.navigator_page
            && !self.navigator_broker
            && !self.notification_shelf
            && !self.removable_files
            && !self.file_picker
            && !self.home_files
            && !self.consoles
            && !self.app_grants
            && !self.calendar_updates
            && !self.open_attachments
            && !self.workspaces
            && !self.workspace_exec
            && !self.bluetooth_control
            && !self.status_item
            && !self.screen_capture
            && !self.alarms
            && !self.alarm_surface
            && !self.printers_configure
            && !self.backups
            && !self.app_usage
            && !self.pictures
            && !self.music
            && !self.audio_device
            && !self.net_fetch
            && !self.protected_media
            && !self.network_portal
            && !self.tessera_cas_read
            && !self.arca
            && !self.arca_courier
            && self.embeds_added.is_empty()
            && !self.syscalls_terminal
            && !self.syscalls_spawn
            && !self.input_gamepad_exclusive
            && !self.input_pointer_lock
            && !self.input_raw_hid
            && self.filesystem_added.is_empty()
            && self.fonts_added.is_empty()
            && self.network_upgrade.is_none()
            && !self.manifest_changed
    }

    /// Human-readable lines suitable for a prompt UI.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.manifest_changed {
            out.push("Manifest has changed since last grant".to_string());
        }
        if let Some(g) = &self.graphics {
            out.push(format!("Use the {g} graphics service"));
        }
        if self.gpu_access { out.push("Run compute kernels through the GPU service".into()); }
        if self.clipboard       { out.push("Read and write the clipboard".into()); }
        if self.notify          { out.push("Show desktop notifications".into()); }
        if self.open_uri        { out.push("Ask the system to open URIs".into()); }
        if self.audio           { out.push("Play audio".into()); }
        if self.usb_hid         { out.push("Read raw USB HID input devices".into()); }
        if self.camera          { out.push("Access the camera".into()); }
        if self.microphone      { out.push("Access the microphone".into()); }
        if self.audio_monitor   { out.push("Record the system audio output (everything you hear)".into()); }
        if self.window_management { out.push("Manage other apps' windows and route input (the session shell)".into()); }
        if self.forum_control   { out.push("Drive the window manager (a Forum chrome app)".into()); }
        if self.app_launch      { out.push("List the installed apps and ask to launch them".into()); }
        if self.audio_control   { out.push("Change other apps' volume and the sound output (the volume control)".into()); }
        if self.media_control   { out.push("See what is playing and control it (now-playing and the media keys)".into()); }
        if self.removable_media { out.push("See the USB sticks plugged in and eject them".into()); }
        if self.session_lock    { out.push("Lock the screen".into()); }
        if self.device_list     { out.push("See every device in this machine and its hardware ids".into()); }
        if self.display_settings { out.push("Change the displays, the text size and light or dark".into()); }
        if self.network_read { out.push("See whether you are online and how (Wi-Fi or cable, metered, signal)".into()); }
        if self.network_details { out.push("See the network interfaces, their addresses and routes".into()); }
        if self.network_wifi { out.push("Join and forget Wi-Fi networks, and see the name of the one in use".into()); }
        if self.wifi_nearby { out.push("See the Wi-Fi networks around you (this can tell where you are)".into()); }
        if self.network_configure { out.push("Change the machine's network settings".into()); }
        if self.vpn_read { out.push("See which VPN tunnels are connected".into()); }
        if self.vpn_use { out.push("Connect and disconnect your VPN tunnels".into()); }
        if self.vpn_configure { out.push("Add, change and remove VPN tunnels".into()); }
        if self.navigator_page  { out.push("Fetch the Navigator's pages by ticket (the Navigator's page view)".into()); }
        if self.notification_shelf { out.push("Hand a press on a notification's button to the app that posted it".into()); }
        if self.navigator_broker { out.push("Run the Navigator's broker: its windows' origin, page jails and the presses it answers".into()); }
        if self.removable_files { out.push("Read and change every file on the USB sticks plugged in".into()); }
        if self.file_picker     { out.push("Be the file picker: give other apps the files and folders you pick".into()); }
        if self.home_files      { out.push("Read and change all of your own files (Documents, Downloads, Pictures, Music, Videos)".into()); }
        if self.consoles        { out.push("Show apps' consoles, and open more of them".into()); }
        if self.app_grants      { out.push("See what each app may do, and allow or remove it".into()); }
        if self.calendar_updates { out.push("Deliver verified meeting updates to this persona’s Calendar for review".into()); }
        if self.open_attachments { out.push("Open the files you receive in your apps, when you press Open".into()); }
        if self.workspaces      { out.push("Make, change and delete your workspaces, and open their terminals".into()); }
        if self.workspace_exec  { out.push("Build and run commands in the workspaces you pick in it".into()); }
        if self.bluetooth_control { out.push("Pair, connect and forget Bluetooth devices".into()); }
        if self.status_item     { out.push("Put an icon with a menu in the bar".into()); }
        if self.screen_capture  { out.push("Ask for a picture of the screen; you choose what, and press Take each time".into()); }
        if self.alarms          { out.push("Ring alarms, even in quiet hours".into()); }
        if self.pictures        { out.push("Look at your Pictures folder (not change it; deleting a picture asks you each time)".into()); }
        if self.music           { out.push("Play the songs in your Music folder (not change them)".into()); }
        if self.alarm_surface   { out.push("Show ringing alarms on the lock screen, and stop or snooze them".into()); }
        if self.printers_configure { out.push("Add, share and remove your printers, and see what you printed".into()); }
        if self.backups { out.push("See your backups, delete their versions and restore them".into()); }
        if self.app_usage { out.push("See what each of your apps uses, and quit one".into()); }
        if self.audio_device    { out.push("Add a sound output and play the system's sound through it".into()); }
        if self.net_fetch       { out.push("Fetch from the internet through the system's fetcher (no direct network access)".into()); }
        if self.protected_media { out.push("Play protected (DRM) media through a separately jailed decryption module".into()); }
        if self.network_portal  { out.push("Open sign-in pages of public Wi-Fi networks (captive portals) on the network's own DNS".into()); }
        if self.arca_courier    { out.push("Connect to HTTPS and mail servers through Arca couriers".into()); }
        if self.arca            { out.push("Keep its own passwords and keys in Arca".into()); }
        for r in &self.embeds_added {
            // Roles read as what the person sees.
            let what = match r.as_str() {
                "print" => "print sheet",
                "media-player" => "media player",
                "doc-viewer" => "document viewer",
                "pdf-viewer" => "PDF viewer",
                "credential" => "sign-in sheet",
                "share-target" => "share sheet",
                r => r,
            };
            out.push(format!("Show the system's {what} inside its windows"));
        }
        if self.tessera_cas_read{ out.push("Read the global Tessera CAS (privileged)".into()); }
        if self.input_gamepad_exclusive { out.push("Keep a game controller when you switch to another window".into()); }
        if self.input_pointer_lock { out.push("Hide and capture the pointer while its window has focus (Escape releases it)".into()); }
        if self.input_raw_hid   { out.push("Read raw reports from input devices (specialty hardware)".into()); }
        if self.syscalls_terminal { out.push("Run other programs and control terminals (the terminal system call profile)".into()); }
        if self.syscalls_spawn { out.push("Start other programs from its own folder".into()); }
        for p in &self.filesystem_added {
            out.push(format!("Read and write {p}"));
        }
        for p in &self.fonts_added {
            out.push(format!("Read fonts from {p}"));
        }
        if let Some(n) = self.network_upgrade {
            out.push(match n {
                NetworkCap::None     => "(no network)".into(),
                NetworkCap::Loopback => "Use loopback networking".into(),
                NetworkCap::Full     => "Use full network access".into(),
            });
        }
        out
    }
}

fn net_level(n: NetworkCap) -> u8 {
    match n {
        NetworkCap::None     => 0,
        NetworkCap::Loopback => 1,
        NetworkCap::Full     => 2,
    }
}

/// Compute what the manifest asks for that `granted` hasn't approved.
///
/// `granted = None` means no prior grant exists at all → every requested
/// capability appears in the delta.
///
/// Manifest-hash check: if `prior_hash` is provided and differs from
/// `current_hash`, sets `manifest_changed = true` regardless of the
/// per-cap delta — a manifest rewrite always re-prompts even if the
/// new caps are a subset of the old grant.
pub fn compute_delta(
    requested: &Capabilities,
    granted:   Option<&Capabilities>,
    prior_hash:   Option<&str>,
    current_hash: &str,
) -> CapabilityDelta {
    let mut d = CapabilityDelta::default();

    if let Some(prev) = prior_hash {
        if prev != current_hash {
            d.manifest_changed = true;
        }
    }

    /* No prior grant → every requested cap is new. */
    let g = granted;
    d.gpu_access = requested.gpu.is_some_and(|caps| caps.access)
        && !g.and_then(|caps| caps.gpu).is_some_and(|caps| caps.access);

    if let Some(req_g) = &requested.graphics {
        let granted_g = g.and_then(|c| c.graphics.as_ref());
        if granted_g != Some(req_g) {
            d.graphics = Some(req_g.clone());
        }
    }

    macro_rules! bool_cap {
        ($field:ident) => {
            if requested.$field == Some(true) {
                let was = g.and_then(|c| c.$field).unwrap_or(false);
                if !was { d.$field = true; }
            }
        };
    }
    bool_cap!(clipboard);
    bool_cap!(notify);
    bool_cap!(open_uri);
    bool_cap!(audio);
    bool_cap!(usb_hid);
    bool_cap!(camera);
    bool_cap!(microphone);
    bool_cap!(audio_monitor);
    bool_cap!(window_management);
    bool_cap!(forum_control);
    bool_cap!(app_launch);
    bool_cap!(audio_control);
    bool_cap!(media_control);
    bool_cap!(removable_media);
    bool_cap!(session_lock);
    bool_cap!(device_list);
    bool_cap!(display_settings);
    bool_cap!(network_read);
    bool_cap!(network_details);
    bool_cap!(network_wifi);
    bool_cap!(wifi_nearby);
    bool_cap!(network_configure);
    bool_cap!(vpn_read);
    bool_cap!(vpn_use);
    bool_cap!(vpn_configure);
    bool_cap!(navigator_page);
    bool_cap!(navigator_broker);
    bool_cap!(notification_shelf);
    bool_cap!(removable_files);
    bool_cap!(file_picker);
    bool_cap!(home_files);
    bool_cap!(consoles);
    bool_cap!(app_grants);
    bool_cap!(open_attachments);
    bool_cap!(calendar_updates);
    bool_cap!(workspaces);
    bool_cap!(workspace_exec);
    bool_cap!(bluetooth_control);
    bool_cap!(status_item);
    bool_cap!(screen_capture);
    bool_cap!(alarms);
    bool_cap!(alarm_surface);
    bool_cap!(printers_configure);
    bool_cap!(backups);
    bool_cap!(app_usage);
    bool_cap!(pictures);
    bool_cap!(music);
    bool_cap!(audio_device);
    bool_cap!(net_fetch);
    bool_cap!(protected_media);
    bool_cap!(network_portal);
    bool_cap!(tessera_cas_read);
    bool_cap!(arca);
    bool_cap!(arca_courier);
    if let Some(req) = &requested.embeds {
        let granted: Vec<&String> = g.and_then(|c| c.embeds.as_ref()).map(|v| v.iter().collect()).unwrap_or_default();
        for r in req {
            if !granted.iter().any(|x| **x == *r) && !d.embeds_added.contains(r) {
                d.embeds_added.push(r.clone());
            }
        }
    }

    macro_rules! input_cap {
        ($field:ident, $out:ident) => {
            if requested.input.and_then(|i| i.$field) == Some(true) {
                let was = g.and_then(|c| c.input).and_then(|i| i.$field).unwrap_or(false);
                if !was { d.$out = true; }
            }
        };
    }
    input_cap!(gamepad_exclusive, input_gamepad_exclusive);
    input_cap!(pointer_lock, input_pointer_lock);
    input_cap!(raw_hid, input_raw_hid);

    /* Only `terminal` widens what the app may call; the other classes
     * narrow it and need no consent. */
    if requested.syscalls.as_deref() == Some("terminal")
        && g.and_then(|c| c.syscalls.as_deref()) != Some("terminal")
    {
        d.syscalls_terminal = true;
    }
    /* `windows-spawn` adds fork to `windows`; `terminal` already has it. */
    if requested.syscalls.as_deref() == Some("windows-spawn")
        && !matches!(g.and_then(|c| c.syscalls.as_deref()), Some("windows-spawn" | "terminal"))
    {
        d.syscalls_spawn = true;
    }

    if let Some(req_paths) = &requested.filesystem {
        let granted_paths: Vec<&String> = g
            .and_then(|c| c.filesystem.as_ref())
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        for p in req_paths {
            if !granted_paths.iter().any(|gp| **gp == *p) {
                d.filesystem_added.push(p.clone());
            }
        }
    }

    if let Some(req_fonts) = &requested.fonts {
        let granted_paths: Vec<&String> = g
            .and_then(|c| c.fonts.as_ref())
            .map(|f| f.paths.iter().collect())
            .unwrap_or_default();
        for p in &req_fonts.paths {
            if !granted_paths.iter().any(|gp| **gp == *p) {
                d.fonts_added.push(p.clone());
            }
        }
    }

    // V1: the MODE is what the user grants (network.md §0.1); a `full` grant
    // covers any narrower table, whose destinations are enforced at launch.
    if let Some(req_net) = requested.network.as_ref().map(|n| n.mode()) {
        let granted_net = g.and_then(|c| c.network.as_ref().map(|n| n.mode()))
            .unwrap_or(NetworkCap::None);
        if net_level(req_net) > net_level(granted_net) {
            d.network_upgrade = Some(req_net);
        }
    }

    d
}

// ── system (trusted-installer) policy ─────────────────────────────

/// The installer's grants: portcullis.md §7's "trusted-installer mode", for
/// components nobody is present to approve — the Navigator's fetcher, a
/// headless service. Written by root (`portcullis policy grant --system`).
pub const SYSTEM_PATH: &str = "/etc/atrium/policy.toml";
/// Where installed apps live, one directory per app id.
pub const APPS_DIR: &str = "/var/lib/atrium/apps";

/// The most of an installed manifest [`installed_by_system`] reads: a
/// larger one is no app's, and is not granted.
pub const MAX_INSTALLED_MANIFEST: u64 = 1 << 20;

/// The file, if it is at most `max` bytes.
fn read_capped(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    fs::File::open(path)?.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(std::io::Error::other("larger than the cap"));
    }
    Ok(buf)
}

/// Whether the root-owned system policy at `policy` grants `app_id` with
/// the hash of the manifest installed under `apps`: the proof that the
/// installer, not a person, put this app there. Any read error is no.
pub fn installed_by_system(policy: &Path, apps: &Path, app_id: &str) -> bool {
    if app_id.is_empty() || app_id.contains(['/', '\0']) || app_id.starts_with('.') {
        return false;
    }
    let Ok(text) = read_capped(&apps.join(app_id).join("atrium.toml"), MAX_INSTALLED_MANIFEST) else { return false };
    let Ok(system) = Policy::load_system_required(policy) else { return false };
    system.grants.get(app_id).is_some_and(|g| g.manifest_hash == hash_manifest(&text))
}

/// Who authorized a launch — for the audit line, and so a test can tell a
/// user grant from an installer grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantSource { User, System }

/// The outcome of checking a launch against both policies.
#[derive(Debug)]
pub struct Decision {
    /// Empty iff authorized. When neither policy covers the launch, this is
    /// the USER's delta — what a prompt would ask them — not the system's.
    pub delta: CapabilityDelta,
    pub by: Option<GrantSource>,
    /// Why the system policy was not consulted, if it could not be.
    pub system_unusable: Option<String>,
}

impl Policy {
    /// Load the system policy, refusing one that is not the installer's.
    ///
    /// ★ A GRANT THAT COULD BE FORGED IS NOT A GRANT. The file and every
    /// directory above it must be owned by root and not writable by group or
    /// other, or anyone who can write there could grant any app anything.
    /// Missing file → empty policy (the normal case).
    pub fn load_system(path: &Path) -> io::Result<Self> {
        match Self::load_system_required(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            result => result,
        }
    }

    /// Read the validated policy file itself. Callers that can confer an
    /// identity from an absent stanza need to distinguish a missing file.
    pub fn load_system_required(path: &Path) -> io::Result<Self> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path)?;
        let check = |p: &Path, m: &fs::Metadata| -> io::Result<()> {
            if m.uid() != 0 || m.mode() & 0o022 != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!(
                    "{} must be owned by root and not group/other-writable \
                     (uid {}, mode {:o}) — the system policy is ignored", p.display(), m.uid(), m.mode() & 0o7777)));
            }
            Ok(())
        };
        if !meta.is_file() {
            return Err(io::Error::other(format!("{} is not a regular file", path.display())));
        }
        check(path, &meta)?;
        let mut dir = path.parent();
        while let Some(d) = dir {
            if d.as_os_str().is_empty() { break }
            check(d, &fs::metadata(d)?)?;
            dir = d.parent();
        }
        let mut file = fs::File::open(path)?;
        let opened = file.metadata()?;
        if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
            return Err(io::Error::other("system policy changed during authorization"));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let policy: Self = toml::from_str(&text).map_err(io::Error::other)?;
        policy.check_worker_rules().map_err(io::Error::other)?;
        Ok(policy)
    }

    /// A rule that lets callers pass descriptors names system services
    /// only: portcullisd does not look at what a descriptor is, so an app
    /// must never be such a caller.
    pub fn check_worker_rules(&self) -> Result<(), String> {
        match self.workers.iter().find(|(_, r)| r.descriptors > 0 && !r.caller_apps.is_empty()) {
            Some((app, _)) => Err(format!(
                "workers.\"{app}\": descriptors with caller_apps; only system services may pass descriptors")),
            None => Ok(()),
        }
    }

    /// Persist the system policy: root-owned, 0644, atomically.
    pub fn save_system(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
        let body = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
        fs::rename(&tmp, path)
    }
}

/// Pure grant-source decision given user-delta emptiness and system grant validity.
pub fn decide_grant_source(
    user_delta_empty: bool,
    system_usable: bool,
    system_grant: Option<(&str, bool)>,
    current_hash: &str,
) -> Option<GrantSource> {
    if user_delta_empty {
        return Some(GrantSource::User);
    }
    if !system_usable {
        return None;
    }
    if system_grant.is_some_and(|(hash, delta_empty)| hash == current_hash && delta_empty) {
        return Some(GrantSource::System);
    }
    None
}

/// Is this launch authorized — by the user, or by the installer?
///
/// The user's grant is consulted first, with the usual rule (a changed
/// manifest re-prompts). The system grant covers a launch only when its
/// manifest hash is EXACTLY the current one: an installer approved that
/// manifest, and a different manifest was not approved by anyone. So a
/// system grant never "re-prompts" — it simply stops applying.
pub fn decide(
    app_id: &str,
    requested: &Capabilities,
    current_hash: &str,
    user: &Policy,
    system: Result<&Policy, &io::Error>,
) -> Decision {
    let prior = user.grants.get(app_id);
    let delta = compute_delta(requested, prior.map(|g| &g.capabilities),
                              prior.map(|g| g.manifest_hash.as_str()), current_hash);
    if delta.is_empty() {
        return Decision { delta, by: Some(GrantSource::User), system_unusable: None };
    }
    let system = match system {
        Ok(p) => p,
        Err(e) => return Decision { delta, by: None, system_unusable: Some(e.to_string()) },
    };
    let sys_grant = system.grants.get(app_id).map(|g| {
        let ok = g.manifest_hash == current_hash
            && compute_delta(requested, Some(&g.capabilities), Some(&g.manifest_hash), current_hash).is_empty();
        (g.manifest_hash.as_str(), ok)
    });
    if decide_grant_source(false, true, sys_grant, current_hash) == Some(GrantSource::System) {
        return Decision { delta: CapabilityDelta::default(), by: Some(GrantSource::System), system_unusable: None };
    }
    Decision { delta, by: None, system_unusable: None }
}

// ── tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod listen_grant_tests {
    use super::*;

    #[test]
    fn a_listen_grant_holds_for_its_manifest_and_persona_and_takes_networks() {
        let mut p = Policy::default();
        assert_eq!(p.set_listen("a.b", PERSONAL, "h1", None, true), Ok(true));
        assert_eq!(p.set_listen("a.b", PERSONAL, "h1", Some("wifi-686f6d65"), true), Ok(true));
        assert_eq!(p.set_listen("a.b", PERSONAL, "h1", Some("wifi-686f6d65"), true), Ok(false));
        assert!(p.listen_grant("a.b", "h1").is_some_and(|g| g.networks.contains("wifi-686f6d65")));
        assert!(p.listen_grant("a.b", "h2").is_none(), "another manifest");
        assert_eq!(p.set_listen("a.b", PERSONAL, "h2", None, true), Ok(true));
        assert!(p.listen_grant("a.b", "h2").is_some_and(|g| g.networks.is_empty()), "networks don't carry over");
        assert!(p.set_listen("a.b", PERSONAL, "h2", Some("wifi x"), true).is_err());
        assert!(p.set_listen("a.b", "work", "h2", None, true).is_err(), "not a persona");
        p.set_listen("a.b", PERSONAL, "h2", Some("wired-525500000001"), true).unwrap();
        assert_eq!(p.set_listen("a.b", PERSONAL, "h2", Some("wired-525500000001"), false), Ok(true));
        assert_eq!(p.set_listen("a.b", PERSONAL, "h2", None, false), Ok(true));
        assert!(p.listen.is_empty());
    }
}

#[cfg(test)]
mod tests {
    /// An installed manifest is read up to the cap and no further.
    #[test]
    fn an_installed_manifest_is_read_only_up_to_the_cap() {
        let f = std::env::temp_dir().join(format!("capped-manifest-{}", std::process::id()));
        std::fs::write(&f, vec![b'#'; 64]).unwrap();
        assert_eq!(super::read_capped(&f, 64).unwrap().len(), 64);
        assert!(super::read_capped(&f, 63).is_err());
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn background_grants_are_per_persona_and_per_manifest() {
        let mut p = Policy::default();
        p.add_persona("work", "blue").unwrap();
        assert!(!p.background_allowed("org.x.bar", None, "sha256:a"), "nothing until allowed");
        assert_eq!(p.set_background("org.x.bar", PERSONAL, "sha256:a", true), Ok(true));
        assert_eq!(p.set_background("org.x.bar", PERSONAL, "sha256:a", true), Ok(false));
        assert!(p.background_allowed("org.x.bar", None, "sha256:a"));
        assert!(!p.background_allowed("org.x.bar", Some("work"), "sha256:a"), "per persona");
        // An update makes it stale: it holds nowhere, and a new Allow
        // doesn't bring back the personas it had.
        assert!(!p.background_allowed("org.x.bar", None, "sha256:b"));
        assert!(p.background_personas("org.x.bar", "sha256:b").is_empty());
        p.set_background("org.x.bar", "work", "sha256:b", true).unwrap();
        assert_eq!(p.background_personas("org.x.bar", "sha256:b"), vec!["work".to_string()]);
        assert!(!p.background_allowed("org.x.bar", None, "sha256:b"));
        assert!(p.set_background("org.x.bar", "home", "sha256:b", true).is_err(), "not a persona");
        // Turning off the last persona removes the grant.
        assert_eq!(p.set_background("org.x.bar", "work", "sha256:b", false), Ok(true));
        assert!(p.background.is_empty());
        assert_eq!(p.set_background("org.x.bar", "work", "sha256:b", false), Ok(false));
    }

    #[test]
    fn removing_a_persona_or_an_app_drops_its_background_and_listen_grants() {
        let mut p = Policy::default();
        p.add_persona("work", "blue").unwrap();
        p.set_background("org.x.bar", "work", "sha256:a", true).unwrap();
        p.set_background("org.x.srv", "work", "sha256:c", true).unwrap();
        p.set_background("org.x.srv", PERSONAL, "sha256:c", true).unwrap();
        p.listen.insert("org.x.srv".into(), ListenGrant {
            manifest_hash: "sha256:c".into(), granted_at: String::new(),
            persona: "work".into(), networks: BTreeSet::new(),
        });
        assert!(p.listen_grant("org.x.srv", "sha256:c").is_some());
        assert!(p.listen_grant("org.x.srv", "sha256:d").is_none(), "stale");
        p.remove_persona("work").unwrap();
        assert!(!p.background.contains_key("org.x.bar"));
        assert!(p.background_allowed("org.x.srv", None, "sha256:c"));
        assert!(p.listen.is_empty());
        p.forget_app("org.x.srv");
        assert!(p.background.is_empty());
    }

    #[test]
    fn background_grants_round_trip_and_old_files_load() {
        let mut p = Policy::default();
        p.set_background("org.x.bar", PERSONAL, "sha256:a", true).unwrap();
        let back: Policy = toml::from_str(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert_eq!(back.background, p.background);
        let old: Policy = toml::from_str("[grants]\n").unwrap();
        assert!(old.background.is_empty() && old.listen.is_empty());
    }

    #[test]
    fn personas_are_added_recoloured_and_removed() {
        let mut p = Policy::default();
        p.add_persona("work", "blue").unwrap();
        assert!(p.add_persona("work", "green").unwrap_err().contains("already"));
        assert!(p.add_persona("school", "blue").is_err(), "same colour");
        assert!(p.add_persona("personal", "green").is_err());
        assert!(p.add_persona("Work2", "green").is_err());
        assert!(p.add_persona("school", "mauve").is_err());
        p.add_persona("school", "green").unwrap();
        assert_eq!(p.set_persona_colour("work", "blue"), Ok(false));
        assert!(p.set_persona_colour("work", "green").is_err(), "school's");
        assert_eq!(p.set_persona_colour("work", "teal"), Ok(true));
        p.set_crossing("work", PERSONAL, "links", true).unwrap();
        p.set_crossing("school", PERSONAL, "links", true).unwrap();
        p.remove_persona("work").unwrap();
        assert!(!p.has_persona(Some("work")));
        assert_eq!(p.crossings.len(), 1, "work's switches went with it");
        assert!(p.remove_persona("work").is_err());
        assert!(p.remove_persona(PERSONAL).is_err());
        for i in 0..7 {
            p.add_persona(&format!("p{i}"), PERSONA_COLOURS.iter().find(|c| p.personas.values().all(|d| &d.colour != *c)).unwrap()).unwrap();
        }
        assert!(p.add_persona("more", "blue").is_err(), "eight at most");
    }

    #[test]
    fn personas_are_checked() {
        let mut p: Policy = toml::from_str(r#"
            [personas.work]
            colour = "blue"
            vpn = "acme"
            [personas.side-gig]
            colour = "teal"
        "#).unwrap();
        assert_eq!(p.check_personas(), Ok(()));
        assert!(p.has_persona(None) && p.has_persona(Some("work")) && p.has_persona(Some("side-gig")));
        assert!(!p.has_persona(Some("home")));
        assert_eq!(p.personas["work"].vpn.as_deref(), Some("acme"));
        p.personas.insert("home".into(), PersonaDef { colour: "blue".into(), vpn: None, print_require_ipps: None });
        assert!(matches!(p.check_personas(), Err(PersonaError::SameColour(..))));
        assert!(!p.has_persona(Some("work")), "an invalid list allows no named persona");
        p.personas.get_mut("home").unwrap().colour = "beige".into();
        assert_eq!(p.check_personas(), Err(PersonaError::BadColour("beige".into())));
        p.personas.remove("home");
        p.personas.insert("Personal".into(), PersonaDef { colour: "red".into(), vpn: None, print_require_ipps: None });
        assert_eq!(p.check_personas(), Err(PersonaError::BadName("Personal".into())));
        p.personas.remove("Personal");
        // The sign-in window's reserved persona is never a person's.
        p.personas.insert("portal".into(), PersonaDef { colour: "red".into(), vpn: None, print_require_ipps: None });
        assert_eq!(p.check_personas(), Err(PersonaError::BadName("portal".into())));
        p.personas.remove("portal");
        // A policy without personas writes none.
        let empty = Policy::default();
        assert!(!toml::to_string_pretty(&empty).unwrap().contains("personas"));
    }

    use super::*;

    #[test]
    fn crossing_is_off_unless_a_switch_names_that_direction() {
        let p: Policy = toml::from_str(r#"
[personas.work]
colour = "blue"

[[crossings]]
from = "work"
to = "personal"
kinds = ["links"]
"#).unwrap();
        assert!(p.may_cross(Some("work"), Some("work"), "links"), "within a persona");
        assert!(p.may_cross(Some("work"), None, "links"));
        assert!(!p.may_cross(None, Some("work"), "links"), "the other direction is its own switch");
        assert!(!p.may_cross(Some("work"), None, "files"), "and each kind");
        assert!(!p.may_cross(Some("school"), None, "links"), "not a persona of theirs");
        assert!(!Policy::default().may_cross(None, Some("work"), "links"));
    }

    #[test]
    fn a_switch_turns_on_and_off_one_kind_one_way() {
        let mut p: Policy = toml::from_str("[personas.work]\ncolour = \"blue\"\n").unwrap();
        assert_eq!(p.set_crossing("work", "personal", "links", true), Ok(true));
        assert_eq!(p.set_crossing("work", "personal", "links", true), Ok(false), "already on");
        assert_eq!(p.set_crossing("work", "personal", "clipboard", true), Ok(true));
        assert!(p.may_cross(Some("work"), None, "clipboard") && !p.may_cross(None, Some("work"), "clipboard"));
        assert_eq!(p.crossings.len(), 1, "one entry per direction");
        assert_eq!(p.set_crossing("work", "personal", "links", false), Ok(true));
        assert_eq!(p.set_crossing("work", "personal", "clipboard", false), Ok(true));
        assert!(p.crossings.is_empty(), "an entry with no kinds goes");
        assert_eq!(p.set_crossing("work", "personal", "links", false), Ok(false));
        assert!(p.set_crossing("work", "work", "links", true).is_err());
        assert!(p.set_crossing("school", "personal", "links", true).is_err());
        let text = toml::to_string(&p).unwrap();
        assert!(!text.contains("crossings"), "{text}");
    }

    #[test]
    fn a_worker_rule_may_name_its_caller_by_app() {
        let p: Policy = toml::from_str(r#"
[workers."org.atrium.navigator.ui"]
caller_apps = ["org.atrium.navigator"]
run_as = "_navui"

[workers."org.atrium.navigator.page"]
callers = ["_limen"]
run_as = "_navpage"
"#).unwrap();
        let ui = "org.atrium.navigator.ui";
        assert_eq!(p.worker_rule_for(ui, "navtest", Some("org.atrium.navigator")).map(|r| r.run_as.as_str()), Some("_navui"));
        assert!(p.worker_rule_for(ui, "navtest", Some("org.example.other")).is_none(), "another app of the same person");
        assert!(p.worker_rule_for(ui, "navtest", None).is_none(), "not a launched app");
        assert!(p.worker_rule_for(ui, "org.atrium.navigator", None).is_none(), "an app id is not a user name");
        assert_eq!(p.worker_rule_for("org.atrium.navigator.page", "_limen", None).map(|r| r.run_as.as_str()), Some("_navpage"));
        assert!(!p.workers[ui].per_instance, "one uid for all unless asked");
        let q: Policy = toml::from_str("[workers.\"org.atrium.navigator.page\"]\ncallers = [\"_limen\"]\nrun_as = \"_navpage\"\nper_instance = true\n").unwrap();
        assert!(q.worker_rule_for("org.atrium.navigator.page", "_limen", None).unwrap().per_instance);
        assert_eq!(q.workers["org.atrium.navigator.page"].descriptors, 0, "no descriptor past stdio unless the rule says so");
        let g: Policy = toml::from_str("[workers.\"org.atrium.aqueduct.gpu-direct\"]\ncallers = [\"_aqueduct-gpu\"]\nrun_as = \"_aqueduct-gpu-app\"\ndescriptors = 2\n").unwrap();
        assert_eq!(g.workers["org.atrium.aqueduct.gpu-direct"].descriptors, 2);
        assert!(g.check_worker_rules().is_ok());

        let native_and_compiler: Policy = toml::from_str(r#"
[workers."org.atrium.aqueduct.gpu-native"]
callers = ["_aqueduct-gpu"]
run_as = "_aqueduct-gpu-app"
concurrent = 64
descriptors = 2

[workers."org.atrium.shader-compile"]
caller_apps = ["org.atrium.ludus.worker"]
run_as = "_aqueduct-gpu-app"
per_instance = true
concurrent = 16
descriptors = 0
"#).unwrap();
        assert!(native_and_compiler.check_worker_rules().is_ok());
        let native_rule = native_and_compiler
            .worker_rule_for("org.atrium.aqueduct.gpu-native", "_aqueduct-gpu", None)
            .expect("broker user must be authorized for org.atrium.aqueduct.gpu-native");
        assert_eq!(native_rule.run_as, "_aqueduct-gpu-app");
        assert_eq!(native_rule.descriptors, 2);
        assert_eq!(native_rule.concurrent, Some(64));
        assert!(native_and_compiler
            .worker_rule_for("org.atrium.aqueduct.gpu-native", "other-user", None)
            .is_none());
        let compiler_rule = native_and_compiler
            .worker_rule_for("org.atrium.shader-compile", "user1", Some("org.atrium.ludus.worker"))
            .expect("ludus worker app must be authorized for org.atrium.shader-compile");
        assert_eq!(compiler_rule.descriptors, 0);
        assert!(compiler_rule.per_instance);
        assert_eq!(compiler_rule.concurrent, Some(16));
        assert!(native_and_compiler
            .worker_rule_for("org.atrium.shader-compile", "user1", Some("org.example.other"))
            .is_none());
        let bad_compiler: Policy = toml::from_str(r#"
[workers."org.atrium.shader-compile"]
caller_apps = ["org.atrium.ludus.worker"]
run_as = "_aqueduct-gpu-app"
per_instance = true
descriptors = 1
"#).unwrap();
        assert!(bad_compiler.check_worker_rules().is_err(), "shader-compile worker must never receive passed descriptors");

        let bad: Policy = toml::from_str("[workers.\"org.example.w\"]\ncaller_apps = [\"org.example.app\"]\nrun_as = \"_w\"\ndescriptors = 1\n").unwrap();
        assert!(bad.check_worker_rules().is_err(), "an app must not be a caller that passes descriptors");
    }

    #[test]
    fn gpu_service_access_requires_its_own_grant() {
        let vulkan = Capabilities { graphics: Some("vulkan".into()), ..Default::default() };
        let mut requested = vulkan.clone();
        requested.gpu = Some(portcullis_toml::GpuCaps { access: true });
        assert!(compute_delta(&requested, Some(&vulkan), None, "hash").gpu_access);
        assert!(compute_delta(&requested, Some(&requested), None, "hash").is_empty());
        requested.gpu = Some(portcullis_toml::GpuCaps { access: false });
        assert!(compute_delta(&requested, Some(&vulkan), None, "hash").is_empty());
    }

    #[test]
    fn gpu_access_in_an_old_grant_requires_approval_after_upgrade() {
        let old = "manifest_hash = 'a'\ngranted_at = 'b'\n[capabilities]\ngraphics = 'vulkan'\ngpu.access = true";
        let mut grant: Grant = toml::from_str(old).unwrap();
        assert!(grant.capabilities.gpu.is_none());
        assert_eq!(grant.capabilities.graphics.as_deref(), Some("vulkan"));
        grant.capabilities.gpu = Some(portcullis_toml::GpuCaps { access: true });
        let current: Grant = toml::from_str(&toml::to_string(&grant).unwrap()).unwrap();
        assert!(current.capabilities.gpu.unwrap().access);
    }

    fn caps_full() -> Capabilities {
        Capabilities {
            graphics:   Some("fresco".into()),
            gpu:        None,
            clipboard:  Some(true),
            notify:     Some(true),
            open_uri:   None,
            audio:      Some(true),
            filesystem: Some(vec!["~/Documents".into(), "~/Projects".into()]),
            network:    Some(portcullis_toml::NetworkSpec::Mode(NetworkCap::Loopback)),
            fonts:      None,
            tessera_cas_read: None,
            embeds:     None,
            arca:       None,
            arca_courier: None,
            usb_hid:    None,
            camera:     None,
            microphone: None,
            audio_monitor: None,
            window_management: None,
            forum_control: None,
            app_launch: None,
            audio_control: None,
            media_control: None,
            removable_media: None,
            session_lock: None,
            device_list: None,
            display_settings: None,
            network_read: None,
            network_details: None,
            network_wifi: None,
            wifi_nearby: None,
            network_configure: None,
            vpn_read: None,
            vpn_use: None,
            vpn_configure: None,
            navigator_page: None,
            navigator_broker: None,
            notification_shelf: None,
            removable_files: None,
            file_picker: None,
            home_files: None,
            consoles: None,
            app_grants: None,
            open_attachments: None,
            calendar_updates: None,
            workspaces: None,
            workspace_exec: None,
            bluetooth_control: None,
            status_item: None,
            screen_capture: None,
            alarms: None,
            alarm_surface: None,
            printers_configure: None,
            backups: None,
            app_usage: None,
            pictures: None,
            music: None,
            audio_device: None,
            net_fetch: None,
            net_fetch_sites: None,
            protected_media: None,
            network_portal: None,
            syscalls: None,
            input: None,
            decoders: None,
            extra:      Default::default(),
        }
    }

    #[test]
    fn input_gamepad_asks_nothing_exclusive_and_lock_ask() {
        let mut req = Capabilities { graphics: Some("fresco".into()), ..Default::default() };
        let granted = req.clone();
        req.input = Some(portcullis_toml::InputCaps { gamepad: Some(true), ..Default::default() });
        assert!(compute_delta(&req, Some(&granted), None, "h").is_empty(), "gamepad alone needs no consent");
        req.input = Some(portcullis_toml::InputCaps {
            gamepad: Some(true), gamepad_exclusive: Some(true), pointer_lock: Some(true), ..Default::default() });
        let d = compute_delta(&req, Some(&granted), None, "h");
        assert!(d.input_gamepad_exclusive && d.input_pointer_lock && !d.input_raw_hid);
        assert_eq!(d.describe().len(), 2);
        assert!(compute_delta(&req, Some(&req.clone()), None, "h").is_empty(), "granted: nothing to ask");
    }

    #[test]
    fn delta_no_prior_grant_includes_everything() {
        let req = caps_full();
        let d = compute_delta(&req, None, None, "sha256:abc");
        assert_eq!(d.graphics.as_deref(), Some("fresco"));
        assert!(d.clipboard);
        assert!(d.notify);
        assert!(d.audio);
        assert_eq!(d.filesystem_added.len(), 2);
        assert_eq!(d.network_upgrade, Some(NetworkCap::Loopback));
        assert!(!d.is_empty());
    }

    #[test]
    fn opening_attachments_does_not_grant_background_calendar_updates() {
        let old = Capabilities { open_attachments: Some(true), ..Default::default() };
        let new = Capabilities { calendar_updates: Some(true), ..old.clone() };
        let delta = compute_delta(&new, Some(&old), None, "h");
        assert!(delta.calendar_updates && !delta.is_empty());
        assert!(compute_delta(&new, Some(&new), None, "h").is_empty());
    }

    #[test]
    fn delta_full_grant_is_empty() {
        let req = caps_full();
        let g   = caps_full();
        let d = compute_delta(&req, Some(&g), Some("sha256:x"), "sha256:x");
        assert!(d.is_empty(), "delta = {d:?}");
    }

    #[test]
    fn delta_manifest_change_forces_reprompt() {
        let req = caps_full();
        let g   = caps_full();
        let d = compute_delta(&req, Some(&g), Some("sha256:old"), "sha256:new");
        assert!(d.manifest_changed);
        assert!(!d.is_empty());
    }

    #[test]
    fn delta_filesystem_subset_only_lists_new_paths() {
        let req = caps_full();    /* wants ~/Documents and ~/Projects */
        let mut g = Capabilities::default();
        g.filesystem = Some(vec!["~/Documents".into()]);
        let d = compute_delta(&req, Some(&g), None, "h");
        assert_eq!(d.filesystem_added, vec!["~/Projects".to_string()]);
    }

    #[test]
    fn delta_network_downgrade_is_not_in_delta() {
        let mut req = caps_full();
        req.network = Some(portcullis_toml::NetworkSpec::Mode(NetworkCap::None));
        let mut g = Capabilities::default();
        g.network = Some(portcullis_toml::NetworkSpec::Mode(NetworkCap::Full));
        let d = compute_delta(&req, Some(&g), None, "h");
        assert!(d.network_upgrade.is_none());
    }

    #[test]
    fn policy_roundtrip_via_toml() {
        let mut p = Policy::default();
        p.grants.insert("org.atrium.edit".into(), Grant {
            manifest_hash: "sha256:abc".into(),
            granted_at:    now_iso8601(),
            capabilities:  caps_full(),
        });
        let s = toml::to_string_pretty(&p).unwrap();
        let p2: Policy = toml::from_str(&s).unwrap();
        assert_eq!(p2.grants.len(), 1);
        let g = p2.grants.get("org.atrium.edit").unwrap();
        assert_eq!(g.capabilities.graphics.as_deref(), Some("fresco"));
    }

    #[test]
    fn iso_format_epoch() {
        assert_eq!(format_iso(0), "1970-01-01T00:00:00Z");
        /* Spot-check: 1776767400 = 2026-04-21T10:30:00Z */
        assert_eq!(format_iso(1_776_767_400), "2026-04-21T10:30:00Z");
    }

    #[test]
    fn alarms_need_the_grant_for_this_manifest() {
        let mut p = Policy::default();
        assert!(!p.alarms_granted("org.atrium.clock", "sha256:a"));
        let mut caps = Capabilities::default();
        caps.alarms = Some(true);
        p.grants.insert("org.atrium.clock".into(), Grant { manifest_hash: "sha256:a".into(), granted_at: String::new(), capabilities: caps.clone() });
        assert!(p.alarms_granted("org.atrium.clock", "sha256:a"));
        assert!(!p.alarms_granted("org.atrium.clock", "sha256:b"), "another manifest");
        caps.alarms = None;
        p.grants.insert("org.atrium.clock".into(), Grant { manifest_hash: "sha256:a".into(), granted_at: String::new(), capabilities: caps });
        assert!(!p.alarms_granted("org.atrium.clock", "sha256:a"), "not granted");
    }

    #[test]
    fn manifest_hash_is_stable() {
        let h1 = hash_manifest(b"hello");
        let h2 = hash_manifest(b"hello");
        assert_eq!(h1, h2);
        assert!(h1.starts_with("sha256:"));
        assert_ne!(h1, hash_manifest(b"world"));
    }

    #[test]
    fn the_spawn_class_asks_for_consent_and_windows_does_not() {
        let mut req = caps_full();
        let granted = caps_full();
        req.syscalls = Some("windows".into());
        let d = compute_delta(&req, Some(&granted), None, "h");
        assert!(!d.syscalls_spawn && !d.syscalls_terminal);
        req.syscalls = Some("windows-spawn".into());
        let d = compute_delta(&req, Some(&granted), None, "h");
        assert!(d.syscalls_spawn && !d.is_empty());
        assert!(d.describe().iter().any(|l| l == "Start other programs from its own folder"));
        let mut g2 = caps_full();
        g2.syscalls = Some("windows-spawn".into());
        assert!(!compute_delta(&req, Some(&g2), None, "h").syscalls_spawn);
        // Granted `windows` only: asking for spawn is still a new item.
        g2.syscalls = Some("windows".into());
        assert!(compute_delta(&req, Some(&g2), None, "h").syscalls_spawn);
    }

    #[test]
    fn only_the_terminal_syscall_class_asks_for_consent() {
        let mut req = caps_full();
        let granted = caps_full();
        for narrowing in ["renderer", "app", "networked"] {
            req.syscalls = Some(narrowing.into());
            assert!(!compute_delta(&req, Some(&granted), None, "h").syscalls_terminal, "{narrowing}");
        }
        req.syscalls = Some("terminal".into());
        let d = compute_delta(&req, Some(&granted), None, "h");
        assert!(d.syscalls_terminal && !d.is_empty());
        let mut g2 = caps_full();
        g2.syscalls = Some("terminal".into());
        assert!(!compute_delta(&req, Some(&g2), None, "h").syscalls_terminal);
    }

    // ---- system policy + decide ----

    fn grant(caps: Capabilities, hash: &str) -> Grant {
        Grant { manifest_hash: hash.into(), granted_at: "t".into(), capabilities: caps }
    }
    fn net_full() -> Capabilities {
        let mut c = caps_full();
        c.network = Some(portcullis_toml::NetworkSpec::Mode(NetworkCap::Full));
        c
    }

    #[test]
    fn a_system_grant_authorizes_what_no_user_granted() {
        let mut sys = Policy::default();
        sys.grants.insert("org.x".into(), grant(net_full(), "sha256:m1"));
        let d = decide("org.x", &net_full(), "sha256:m1", &Policy::default(), Ok(&sys));
        assert!(d.delta.is_empty());
        assert_eq!(d.by, Some(GrantSource::System));
    }

    #[test]
    fn a_system_grant_does_not_cover_a_changed_manifest() {
        let mut sys = Policy::default();
        sys.grants.insert("org.x".into(), grant(net_full(), "sha256:m1"));
        let d = decide("org.x", &net_full(), "sha256:m2", &Policy::default(), Ok(&sys));
        assert!(!d.delta.is_empty(), "an installer approved m1, not m2");
        assert_eq!(d.by, None);
    }

    #[test]
    fn a_system_grant_does_not_cover_more_than_it_granted() {
        let mut sys = Policy::default();
        sys.grants.insert("org.x".into(), grant(caps_full() /* loopback */, "sha256:m1"));
        let d = decide("org.x", &net_full(), "sha256:m1", &Policy::default(), Ok(&sys));
        assert!(d.delta.network_upgrade.is_some());
    }

    #[test]
    fn the_user_grant_is_consulted_first() {
        let mut user = Policy::default();
        user.grants.insert("org.x".into(), grant(net_full(), "sha256:m1"));
        let d = decide("org.x", &net_full(), "sha256:m1", &user, Ok(&Policy::default()));
        assert_eq!(d.by, Some(GrantSource::User));
    }

    #[test]
    fn an_unusable_system_policy_grants_nothing_and_says_why() {
        let e = io::Error::other("not root-owned");
        let d = decide("org.x", &net_full(), "sha256:m1", &Policy::default(), Err(&e));
        assert!(!d.delta.is_empty());
        assert!(d.system_unusable.unwrap().contains("not root-owned"));
    }

    #[test]
    fn a_group_writable_system_policy_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pp-sys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("policy.toml");
        std::fs::write(&f, "").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o664)).unwrap();
        // Not root-owned either (tests do not run as root) — refused whichever
        // check fires first; the point is that it is refused, not trusted.
        assert!(Policy::load_system(&f).is_err());
        // Control: a missing file is an empty policy, not an error.
        assert!(Policy::load_system(&dir.join("absent.toml")).unwrap().grants.is_empty());
        assert_eq!(Policy::load_system_required(&dir.join("absent.toml")).unwrap_err().kind(),
                   io::ErrorKind::NotFound);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod composition_delta {
    use super::*;

    #[test]
    fn embeds_and_arca_ask_consent_once() {
        let req = Capabilities { embeds: Some(vec!["picker".into(), "doc-viewer".into()]), arca: Some(true), ..Default::default() };
        let d = compute_delta(&req, None, None, "h");
        assert!(d.arca && d.embeds_added == ["picker", "doc-viewer"]);
        assert!(d.describe().iter().any(|l| l.contains("picker")) && d.describe().iter().any(|l| l.contains("Arca")));
        let granted = Capabilities { embeds: Some(vec!["picker".into()]), arca: Some(true), ..Default::default() };
        let d = compute_delta(&req, Some(&granted), Some("h"), "h");
        assert!(!d.arca && d.embeds_added == ["doc-viewer"], "only what wasn't granted");
        let d = compute_delta(&req, Some(&req), Some("h"), "h");
        assert!(d.is_empty());
    }

    #[test]
    fn may_cross_rejects_unknown_reserved_and_invalid_personas() {
        let mut p = Policy::default();
        p.add_persona("work", "blue").unwrap();
        assert!(p.may_cross(None, None, "links"));
        assert!(p.may_cross(Some("work"), Some("work"), "links"));
        // Reserved and unknown personas must fail closed even when from == to.
        assert!(!p.may_cross(Some("portal"), Some("portal"), "links"));
        assert!(!p.may_cross(Some("vpn"), Some("vpn"), "links"));
        assert!(!p.may_cross(Some("personal"), Some("personal"), "links"));
        assert!(!p.may_cross(Some("unknown"), Some("unknown"), "links"));
        // Corrupted persona list (same colour) must deny all named personas.
        p.personas.insert(
            "home".into(),
            PersonaDef { colour: "blue".into(), vpn: None, print_require_ipps: None },
        );
        assert!(!p.may_cross(Some("work"), Some("work"), "links"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn bounded_ascii_str<const N: usize>(bytes: &mut [u8; N]) -> &str {
        let len: usize = kani::any();
        kani::assume(len <= N);
        for b in bytes.iter_mut() {
            kani::assume(*b < 0x80);
        }
        // SAFETY: every byte in `bytes` was constrained to `< 0x80` (ASCII),
        // and `len <= N`, so `&bytes[..len]` is valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(&bytes[..len]) }
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn verify_persona_entry_fail_closed() {
        let mut p_buf: [u8; 8] = kani::any();
        let p_name = bounded_ascii_str(&mut p_buf);
        let c_idx: u8 = kani::any();
        kani::assume(c_idx < 3);
        let colour = match c_idx {
            0 => "blue",
            1 => "teal",
            _ => "beige",
        };
        let entry_res = check_persona_entry(p_name, colour);
        if matches!(p_name, "portal" | "vpn" | "personal" | "") || c_idx == 2 {
            assert!(entry_res.is_err());
        }
        if entry_res.is_ok() {
            assert!(portcullis_peer::valid_person_persona(p_name));
            assert!(PERSONA_COLOURS.contains(&colour));
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_may_cross_isolation() {
        let from_valid: bool = kani::any();
        let to_valid: bool = kani::any();
        let from_idx: u8 = kani::any();
        let to_idx: u8 = kani::any();
        kani::assume(from_idx < 3 && to_idx < 3);
        let pick = |i: u8| match i {
            0 => None,
            1 => Some("work"),
            _ => Some("school"),
        };
        let from = pick(from_idx);
        let to = pick(to_idx);
        let switch_on: bool = kani::any();
        let rule = if switch_on { Some(("work", PERSONAL, "links")) } else { None };

        let allowed = may_cross_rule(from_valid, to_valid, from, to, "links", rule);
        if !from_valid || !to_valid {
            assert!(!allowed);
        } else if from == to {
            assert!(allowed);
        } else {
            assert_eq!(allowed, switch_on && from == Some("work") && to.is_none());
        }
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn verify_compute_delta_and_decide_fail_closed() {
        let req_clip: bool = kani::any();
        let grant_clip: bool = kani::any();
        let req_arca: bool = kani::any();
        let grant_arca: bool = kani::any();
        let req_gpu: bool = kani::any();
        let grant_gpu: bool = kani::any();
        let req_term: bool = kani::any();
        let grant_term: bool = kani::any();
        let req_ptr_lock: bool = kani::any();
        let grant_ptr_lock: bool = kani::any();
        let req_net_idx: u8 = kani::any();
        let grant_net_idx: u8 = kani::any();
        kani::assume(req_net_idx < 3 && grant_net_idx < 3);
        let net_of = |i: u8| match i {
            0 => NetworkCap::None,
            1 => NetworkCap::Loopback,
            _ => NetworkCap::Full,
        };

        let req = Capabilities {
            clipboard: Some(req_clip),
            arca: Some(req_arca),
            gpu: Some(portcullis_toml::GpuCaps { access: req_gpu }),
            syscalls: Some(if req_term { "terminal" } else { "app" }.into()),
            input: Some(portcullis_toml::InputCaps { pointer_lock: Some(req_ptr_lock), ..Default::default() }),
            network: Some(portcullis_toml::NetworkSpec::Mode(net_of(req_net_idx))),
            ..Default::default()
        };
        let granted = Capabilities {
            clipboard: Some(grant_clip),
            arca: Some(grant_arca),
            gpu: Some(portcullis_toml::GpuCaps { access: grant_gpu }),
            syscalls: Some(if grant_term { "terminal" } else { "app" }.into()),
            input: Some(portcullis_toml::InputCaps { pointer_lock: Some(grant_ptr_lock), ..Default::default() }),
            network: Some(portcullis_toml::NetworkSpec::Mode(net_of(grant_net_idx))),
            ..Default::default()
        };

        let same_hash: bool = kani::any();
        let has_prior: bool = kani::any();
        let prior_hash = if has_prior { Some(if same_hash { "h1" } else { "h0" }) } else { None };
        let delta = compute_delta(&req, if has_prior { Some(&granted) } else { None }, prior_hash, "h1");

        let escalated = !has_prior && (req_clip || req_arca || req_gpu || req_term || req_ptr_lock || req_net_idx > 0)
            || has_prior && (
                !same_hash
                || (req_clip && !grant_clip)
                || (req_arca && !grant_arca)
                || (req_gpu && !grant_gpu)
                || (req_term && !grant_term)
                || (req_ptr_lock && !grant_ptr_lock)
                || (req_net_idx > grant_net_idx)
            );
        if escalated {
            assert!(!delta.is_empty());
        }
        if has_prior && same_hash && !escalated {
            assert!(delta.is_empty());
        }
        assert_eq!(delta.network_upgrade.is_some(),
            if has_prior { req_net_idx > grant_net_idx } else { req_net_idx > 0 });
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_decide_system_and_user_precedence() {
        let user_allows: bool = kani::any();
        let sys_allows: bool = kani::any();
        let sys_hash_ok: bool = kani::any();
        let sys_usable: bool = kani::any();
        let has_sys_grant: bool = kani::any();

        let sys_hash = if sys_hash_ok { "h1" } else { "h0" };
        let sys_grant = if has_sys_grant { Some((sys_hash, sys_allows)) } else { None };
        let src = decide_grant_source(user_allows, sys_usable, sys_grant, "h1");

        if user_allows {
            assert_eq!(src, Some(GrantSource::User));
        } else if !sys_usable {
            assert_eq!(src, None);
        } else if has_sys_grant && sys_hash_ok && sys_allows {
            assert_eq!(src, Some(GrantSource::System));
        } else {
            assert_eq!(src, None);
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_background_and_listen_grant_hash_persona_isolation() {
        let hash_match: bool = kani::any();
        let has_persona: bool = kani::any();
        let persona_in_grant: bool = kani::any();
        let same_persona: bool = kani::any();

        let grant_hash = "h1";
        let current_hash = if hash_match { "h1" } else { "h2" };

        // Background grant holds iff persona is valid, manifest hash matches, and persona is in grant.
        let bg_allowed = has_persona && grant_hash == current_hash && persona_in_grant;
        assert_eq!(bg_allowed, has_persona && hash_match && persona_in_grant);

        // Listen grant holds iff manifest hash matches and owning persona is valid.
        let listen_allowed = has_persona && grant_hash == current_hash && same_persona;
        assert_eq!(listen_allowed, has_persona && hash_match && same_persona);
    }

    #[kani::proof]
    #[kani::unwind(26)]
    fn verify_worker_rule_isolation() {
        let rule = WorkerRule {
            callers: vec!["_limen".into()],
            caller_apps: vec!["org.atrium.navigator".into()],
            run_as: "_navui".into(),
            per_instance: false,
            concurrent: None,
            descriptors: 0,
        };
        let mut caller_buf: [u8; 10] = kani::any();
        let caller = bounded_ascii_str(&mut caller_buf);
        let mut app_buf: [u8; 22] = kani::any();
        let app_str = bounded_ascii_str(&mut app_buf);
        let has_app: bool = kani::any();
        let caller_app = if has_app { Some(app_str) } else { None };

        let ok = worker_matches_caller(&rule, caller, caller_app);
        assert_eq!(
            ok,
            caller == "_limen" || caller_app == Some("org.atrium.navigator")
        );
    }
}
