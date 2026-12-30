//! Schema types for atrium.toml — deserialised from TOML via serde.
//!
//! Validation (separate from parsing) lives in `validate.rs` and runs
//! against an already-deserialised `Manifest`. This split keeps the
//! schema free of business rules and makes `Manifest` easy to use as
//! a typed configuration object once it's been validated.
//!
//! Unknown top-level sections and unknown keys in every section but
//! `[capabilities]` are refused at parse time (`deny_unknown_fields`).
//! Unknown keys within `[capabilities]` are NOT rejected: validation warns
//! about them (spec §3.3), for forward compatibility.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub app:          AppSection,
    /// Bundle/distribution facts: form (native|ir) + target arches + the entry's
    /// canonical home. Optional for back-compat; see atrium-bundle-format.md §4.
    /// Folded in from the former insula-manifest `[bundle]` section as part of
    /// unifying the two manifest schemas onto one `atrium.toml`.
    pub bundle:       Option<BundleSection>,
    #[serde(default)]
    pub capabilities: Capabilities,
    pub setup:        Option<SetupSection>,
    pub resources:    Option<ResourcesSection>,
    pub supervision:  Option<SupervisionSection>,
    /// `[background.resident]` (background-apps.md §3.1): the app asks to run
    /// while the person is signed in, supervised. A request only: nothing
    /// runs in the background until the person allows it, per persona.
    pub background:   Option<BackgroundSection>,
    /// `[[opens]]`: the file types the app opens (opening-files.md §5.1).
    /// Eligibility only: it puts the app on a type's "Open with" list and
    /// gives it no file.
    #[serde(default)]
    pub opens:        Vec<OpensSection>,
    /// `[[links]]`: the link schemes the app takes (opening-links.md
    /// §4.1). Eligibility only, as for `[[opens]]`.
    #[serde(default)]
    pub links:        Vec<LinksSection>,
    /// `[[workers]]` (app-composition.md §4.1, dev-tools-plan.md M5): parts
    /// of the app that parse what it doesn't trust, entries in the same
    /// bundle under the same signature, each run in a jail of its own as a
    /// uid of its own per (person, app, worker), with no capability at all
    /// (decision C3). Only this app's core may call them.
    #[serde(default)]
    pub workers:      Vec<WorkerSection>,
    /// Library updates delegated to a named catalog publisher.
    #[serde(default, rename = "shared-runtime", skip_serializing_if = "Vec::is_empty")]
    pub shared_runtimes: Vec<RuntimeRequirement>,
    /// `[roles]` (app-composition.md §5.1): the Limen roles the app serves.
    pub roles:        Option<RolesSection>,
    /// `[ipc]` (app-composition.md §5.1): Aqueduct services it provides and uses.
    pub ipc:          Option<IpcSection>,
    /// `[performance]` (game-mode.md §2.3): advisory workload profile hint.
    /// Never grants capabilities or bypasses user consent.
    pub performance:  Option<PerformanceSection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRequirement {
    pub id: String,
    pub catalog: String,
    pub publisher: String,
    pub abi: String,
    /// Exact signed manifest digest when a publisher forbids floating updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
}

impl RuntimeRequirement {
    pub fn authority(&self) -> String {
        format!("runtime:{} from {} in {} (ABI {}, {})", self.id, self.publisher, self.catalog,
            self.abi, self.pin.as_deref().unwrap_or("compatible revisions"))
    }
}

/// One `[[workers]]` entry.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSection {
    /// What the core calls it by: `[a-z0-9-]`, unique in the manifest.
    pub name:      String,
    /// Its program, a path in the bundle (as `[app] entry`).
    pub entry:     String,
    /// What it's given: an open descriptor (`fd`, read-only) or messages on
    /// a socket (`message`).
    #[serde(default)]
    pub input:     WorkerInput,
    /// `call`: a fresh jail per call. `session`: one jail for many calls,
    /// until the core lets go.
    #[serde(default)]
    pub lifetime:  WorkerLifetime,
    /// A memory ceiling, as `[resources] memory` ("512M").
    pub memory:    Option<String>,
    /// Time per call ("10s", "2m"): the SDK ends a call that takes longer.
    pub cpu:       Option<String>,
    /// `jail` (the default) or `capsicum`: a Capsicum child of the core's,
    /// for many tiny calls (decision C4).
    #[serde(default)]
    pub isolation: WorkerIsolation,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerInput { #[default] Fd, Message }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerLifetime { #[default] Call, Session }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerIsolation { #[default] Jail, Capsicum }

/// `[roles]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RolesSection {
    /// Roles it provides (limen.md §3.1): `share-target`, `doc-viewer`, ...
    #[serde(default)]
    pub implements: Vec<String>,
    /// `[roles.share-target]`: what the app takes when it is chosen in the
    /// share sheet (share-sheet.md §4).
    #[serde(rename = "share-target")]
    pub share_target: Option<ShareTargetSection>,
    /// `[roles.app-settings]`: the app's own settings pane, in Settings
    /// (curia.md §15).
    #[serde(rename = "app-settings")]
    pub app_settings: Option<AppSettingsSection>,
    /// `[roles.editor-extension]`: an Artifex plugin (dev-tools.md §3.8).
    #[serde(rename = "editor-extension")]
    pub editor_extension: Option<EditorExtensionSection>,
    /// `[roles.pinned]`: the program that draws the app's pinned Limen
    /// roles (`contact-picker`, `contact-field` for Contacts, contacts.md
    /// §14), run by limend for another app's embed.
    pub pinned: Option<PinnedSection>,
}

/// `[roles.pinned]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedSection {
    /// Its program, a path in the bundle: run as the app's own uid in the
    /// embedding app's persona, with no capability of the app's and only
    /// what its role mounts.
    pub entry: String,
}

/// `[roles.editor-extension]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditorExtensionSection {
    /// Artifex's language names it is started for (`rust`, `c`,
    /// `markdown`), or `*` for every file.
    pub languages: Vec<String>,
    /// Its commands' ids, shown in the Plugins view before it is switched
    /// on; the palette shows only these.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Its panel's title, if it draws one.
    pub panel: Option<String>,
    /// Asks for the workspace read-only at `/work` (D28), granted per
    /// workspace when the person switches it on.
    #[serde(default, rename = "workspace-read")]
    pub workspace_read: bool,
}

/// A settings pane's `data`: a relative folder of 1 to 8 plain names
/// (`a-z A-Z 0-9 . _ -`, never `.` or `..`), not under `dev/` or `atrium/`,
/// where the jail's own mounts go.
pub fn pane_data_ok(d: &str) -> bool {
    if d.is_empty() || d.len() > 255 {
        return false;
    }
    let b = d.as_bytes();
    let mut parts = 1usize;
    let mut seg_start = 0usize;
    let mut i = 0;
    while i <= b.len() {
        if i == b.len() || b[i] == b'/' {
            if parts > 8 {
                return false;
            }
            let seg = &b[seg_start..i];
            if seg.is_empty() || seg == b"." || seg == b".." {
                return false;
            }
            if parts == 1 && (seg == b"dev" || seg == b"atrium") {
                return false;
            }
            let mut j = 0;
            while j < seg.len() {
                let ch = seg[j];
                if !(ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-')) {
                    return false;
                }
                j += 1;
            }
            parts += 1;
            seg_start = i + 1;
        }
        i += 1;
    }
    true
}

/// `[roles.app-settings]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppSettingsSection {
    /// Its program, a path in the bundle: run as the app's own uid in a
    /// persona, with no capability of the app's.
    pub entry: String,
    /// The folder of the app's the pane works on, a relative path in the
    /// app's jail (`var/db/navigatord`). portcullisd keeps it outside the
    /// app's overlay, in the persona's key group, and mounts it there in the
    /// app's jail and at `/app-data` in the pane's, so the pane never
    /// reaches anything else of the app's (its overlay could shadow the
    /// signed bundle). It may not be a path the bundle has.
    pub data: String,
}

/// `[roles.share-target]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShareTargetSection {
    /// Media types it takes: `text/plain`, a family (`image/*`) or
    /// anything (`*/*`). Without the section an app that implements the
    /// role takes anything; with it, only these.
    #[serde(default)]
    pub mime: Vec<String>,
}

/// `[ipc]`: service names with a version, `com.example.photos.library/1`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IpcSection {
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub uses:     Vec<String>,
}

impl Manifest {
    /// The worker called `name`, if the manifest declares one.
    pub fn worker(&self, name: &str) -> Option<&WorkerSection> {
        self.workers.iter().find(|w| w.name == name)
    }
}

/// One `[[links]]` entry: schemes (`mailto`, the app's own).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinksSection {
    pub schemes: Vec<String>,
}

/// One `[[opens]]` entry: media types from the system table
/// (`atrium-types`), and whether the app changes them.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpensSection {
    pub types: Vec<String>,
    #[serde(default)]
    pub mode:  OpenMode,
}

#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OpenMode {
    /// Reads the file: it gets a read-only descriptor.
    #[default]
    View,
    /// Changes the file in place: a read-write descriptor when the file
    /// and its place are writable.
    Edit,
}

/// Most types one app may declare (opening-files.md §5.1).
pub const MAX_OPENS: usize = 64;

impl Manifest {
    /// How the app opens `mime`, if it declares it.
    pub fn opens(&self, mime: &str) -> Option<OpenMode> {
        self.opens.iter().find(|o| o.types.iter().any(|t| t == mime)).map(|o| o.mode)
    }

    /// Whether the app takes links of `scheme`.
    pub fn takes_link(&self, scheme: &str) -> bool {
        self.links.iter().any(|l| l.schemes.iter().any(|s| s == scheme))
    }

    /// For the install screen: "Opens links: mailto, org.example.notes".
    pub fn links_line(&self) -> Option<String> {
        let mut v: Vec<&str> = Vec::new();
        for s in self.links.iter().flat_map(|l| l.schemes.iter()) {
            if !v.contains(&s.as_str()) {
                v.push(s);
            }
        }
        (!v.is_empty()).then(|| format!("Opens links: {}", v.join(", ")))
    }

    /// The words for what `[background.resident]` and `listen` ask
    /// (background-apps.md §3.2, §4.2): the install sheet, Settings › Apps,
    /// the launch prompt and Artifex's Package card all show these, so they
    /// never drift. Each is a separate switch the person turns on, never
    /// part of what Allow grants.
    pub fn background_lines(&self) -> Vec<String> {
        let mut v = Vec::new();
        match self.resident().map(|r| r.start) {
            Some(ResidentStart::SignIn) => v.push("Opens when you sign in and keeps running in the background (if you allow it)".into()),
            Some(ResidentStart::Manual) => v.push("Keeps running in the background once opened (if you allow it)".into()),
            None => {}
        }
        for l in self.listen() {
            let proto = if l.proto == crate::network::Proto::Udp { " (UDP)" } else { "" };
            v.push(match l.from {
                crate::network::ListenFrom::LocalNetwork => format!(
                    "Lets devices on your network connect on port {}{proto} (if you allow it, per network)", l.port),
                crate::network::ListenFrom::ThisComputer => format!(
                    "Lets your own programs on this computer connect on port {}{proto} (if you allow it)", l.port),
            });
        }
        v
    }

    /// For the install screen: "Opens Audio: FLAC audio, MP3 audio", one
    /// line per mode and family, as the system table names them.
    pub fn opens_lines(&self) -> Vec<String> {
        let mut groups: Vec<(OpenMode, &'static str, Vec<&'static str>)> = Vec::new();
        for o in &self.opens {
            for t in o.types.iter().filter_map(|t| atrium_types::by_mime(t)) {
                let fam = t.family.words();
                match groups.iter_mut().find(|(m, f, _)| *m == o.mode && *f == fam) {
                    Some((_, _, v)) if v.contains(&t.words) => {}
                    Some((_, _, v)) => v.push(t.words),
                    None => groups.push((o.mode, fam, vec![t.words])),
                }
            }
        }
        groups
            .into_iter()
            .map(|(m, f, v)| format!("{} {} files: {}", if m == OpenMode::Edit { "Open and change" } else { "Open" }, f.to_lowercase(), v.join(", ")))
            .collect()
    }
}

/// An immutable physical-renderer dependency carried by a signed release.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RendererDependency {
    pub namespace: String,
    pub digest: String,
    pub mode: RendererMode,
    pub project: Option<String>,
    pub purpose: Option<String>,
    pub package_signature: Option<String>,
    pub grant_signature: Option<String>,
    pub expires: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RendererMode { Public, TitlePrivate, Shared }

/// `[bundle]` — distribution facts (atrium-bundle-format.md §4). Carried in the
/// one canonical `atrium.toml` so a bundle can declare its form + target arches +
/// canonical entry, which the legacy `portcullis-toml` schema couldn't express.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BundleSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renderer: Option<RendererDependency>,
    #[serde(default)]
    pub form:   BundleForm,
    #[serde(default)]
    pub arches: Vec<String>,
    /// Canonical home for the entry path. When absent the loader falls back to
    /// `[app].entry` (the legacy location) — see [`Manifest::entry`].
    pub entry:  Option<String>,
    /// `sha256:<hex>` of the bundle's `content.index` (every file's path,
    /// mode, size and SHA-256), so the manifest's one signature covers every
    /// byte (opifex.md §4.2). Written by `opifex pack`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Libraries the programs load at run time (`dlopen`) that no
    /// `DT_NEEDED` names (dev-tools-plan.md M4): file names, `*` and `?`
    /// allowed (`libvulkan.so.1`, `libfoo_plugin_*.so`), looked up where
    /// the loader looks; each comes into the bundle with its own
    /// libraries. Read by `cargo atrium bundle` and Run.
    #[serde(default, rename = "extra-libs", skip_serializing_if = "Vec::is_empty")]
    pub extra_libs: Vec<String>,
}

/// An `[bundle] extra-libs` entry: a library's file name, with `*` and `?`
/// for any characters, never a path.
pub fn valid_extra_lib(p: &str) -> bool {
    !p.is_empty() && p.len() <= 128 && p.contains(".so") && !p.starts_with('.')
        && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-*?".contains(&b))
}

/// Whether file name `name` matches pattern `pat` (`*` any run, `?` one).
pub fn glob_match(pat: &str, name: &str) -> bool {
    let (p, n) = (pat.as_bytes(), name.as_bytes());
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star_pi = None;
    let mut match_ni = 0usize;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            match_ni = ni;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ni += 1;
            ni = match_ni;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// How the entry artifact is shipped: a native ELF per arch, or a portable IR
/// (WASM) that install-time AOT compiles (insula.md §3.2–3.3).
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BundleForm {
    #[default]
    Native,
    Ir,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSection {
    pub id:          String,
    pub name:        String,
    pub version:     String,
    pub entry:       String,
    /// SDK/ABI generation the app targets (folded in from insula-manifest). Optional.
    #[serde(rename = "sdk-version")]
    pub sdk_version: Option<String>,
    pub description: Option<String>,
    /// Icon the shell shows for this app — a named icon (e.g. "terminal", resolved
    /// against the system icon set) or a path to an SVG the app bundles. `None` →
    /// the shell falls back to a default. A bundle path is a relative `.svg`
    /// (see `icon::is_bundle_path`), read by `icon::read_bundle_svg`.
    pub icon:        Option<String>,
    /// The least careful way the publisher allows its updates to be applied
    /// (opifex.md §11, insula §14.3): `"auto"` (in the background; the
    /// default), `"notify"` (the person picks when), `"required"` (installed
    /// before the next start). A person may choose more care, never less.
    pub updates:     Option<String>,
    /// Optional app category hint (e.g. `"game"`, game-mode.md §2.3).
    /// Advisory only; never grants privileges or bypasses user consent.
    pub category:    Option<String>,
    /// The bundle's other programs under `bin/` (`bin/calc`): its console's
    /// commands, which the console finds on its PATH, and helpers the app
    /// runs itself. They grant nothing; they are here so the signed manifest
    /// names every program the bundle ships (Opifex refuses a `bin/` file
    /// it doesn't name) and a build recipe can be held to it.
    #[serde(default)]
    pub commands:    Vec<String>,
}

/// At most this many `[app].commands`.
pub const MAX_COMMANDS: usize = 16;

/// The update timing classes [`AppSection::updates`] may name.
pub const UPDATE_CLASSES: [&str; 3] = ["auto", "notify", "required"];

/// Permitted `[app].category` values (game-mode.md §2.3).
pub const APP_CATEGORIES: [&str; 1] = ["game"];

/// Permitted `[performance].profile` values (game-mode.md §§2.2–2.3).
pub const PERFORMANCE_PROFILES: [&str; 2] = ["interactive-realtime", "media-playback"];

/// `[performance]` (game-mode.md §2.3): advisory workload profile hint.
/// Never grants privileges or bypasses user consent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceSection {
    pub profile: Option<String>,
}

/// Capability set. Used in two places: top-level `[capabilities]`
/// (runtime) and `[setup.capabilities]` (overrides during setup).
///
/// `extra` captures unknown keys for the validator to warn about
/// without rejecting (forward compat). All known capability keys
/// are explicit fields.
/// Whether a person-grantable capability still leaves the app its console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Console {
    /// The grant only serves the app's own use (a bar item, asking for a
    /// screenshot, posting its alarms): the app stays the person's, console
    /// and all.
    Kept,
    /// The person may grant it, but an app holding it counts as the
    /// system's and has no console: the grant reaches past the app's own
    /// data (any site's bytes, protected media keys), so its files are not
    /// for editing by hand (homes.md §4, H5).
    Lost,
}

/// The system-only capabilities a person may allow an ordinary app
/// (curia.md §13); every other system-only name is restricted. The one
/// list both [`Capabilities::restricted`] and
/// [`Capabilities::part_of_system`] read, so they cannot drift apart.
pub const PERSON_GRANTABLE: &[(&str, Console)] = &[
    ("net-fetch", Console::Lost),
    ("protected-media", Console::Lost),
    ("status-item", Console::Kept),
    ("screen-capture", Console::Kept),
    ("alarms", Console::Kept),
    ("pictures", Console::Kept),
    ("music", Console::Kept),
];

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Capabilities {
    pub graphics:   Option<String>,             /* "fresco-socket", "vulkan-socket", "fresco" or "vulkan" */
    /// Access to Fresco's per-connection GPU compute channel.
    pub gpu: Option<GpuCaps>,
    pub clipboard:  Option<bool>,
    pub notify:     Option<bool>,
    #[serde(rename = "open-uri")]
    pub open_uri:   Option<bool>,
    pub audio:      Option<bool>,
    pub filesystem: Option<Vec<String>>,
    /// A mode string or a table of finer grants — see crate::network.
    pub network:    Option<crate::network::NetworkSpec>,
    pub fonts:      Option<FontsCap>,
    #[serde(rename = "tessera-cas-read")]
    pub tessera_cas_read: Option<bool>,         /* restricted: services only */
    #[serde(rename = "usb-hid")]
    pub usb_hid:    Option<bool>,               /* restricted */
    pub camera:     Option<bool>,
    pub microphone: Option<bool>,
    /// Tap the system audio output or another app's stream (the audio
    /// screen-record). Restricted + prominently surfaced — designed against
    /// the PulseAudio monitor-source leak (Lyra §9, enforced by Choragus).
    #[serde(rename = "audio-monitor")]
    pub audio_monitor: Option<bool>,
    /// Manage other apps' windows + route input across the whole session (the
    /// display analog of `audio-monitor`): cross-app window enumeration/control +
    /// input routing. Restricted — held only by the trusted session shell (Forum);
    /// normal apps get `graphics` (their own windows only). Enforced by the WM the
    /// way Choragus enforces the audio caps (display §12.5).
    #[serde(rename = "window-management")]
    pub window_management: Option<bool>,
    /// Drive the session's window manager over `forum-ctl` — the chrome apps
    /// (dock/bar/shelf/overview) that ask the WM core to list/focus surfaces. Held
    /// only by Forum's own chrome; ordinary apps get `graphics` (their own windows).
    /// Strictly weaker than `window-management` (the core mediates every intent),
    /// but still restricted so a random app can't drive the shell.
    #[serde(rename = "forum-control")]
    pub forum_control: Option<bool>,
    /// Ask portcullisd to list the installed apps and to launch one — the app
    /// LAUNCHER's grant (Forum's dock today). It is only ever the requester: the
    /// TCB still does the manifest verify, the policy check, the per-app uid and
    /// the jail, exactly as for a launch from the CLI. Restricted, and strictly
    /// narrower than handing an app the app tree: the daemon decides what the
    /// catalog contains, so the holder learns what it is allowed to launch and
    /// nothing else about the filesystem.
    #[serde(rename = "app-launch")]
    pub app_launch: Option<bool>,
    /// The volume UI's grant (Forum, Curia): list the session user's apps that
    /// are playing and set their volume, mute, the master level and the output,
    /// over choragusd's `audio-control/` socket. It hears nothing and reads no
    /// samples (that is `audio-monitor`). Restricted so an app can't silence or
    /// blast another (lyra-v1.md §7).
    #[serde(rename = "audio-control")]
    pub audio_control: Option<bool>,
    /// Now-playing and the media keys (Forum, the lock screen): see the
    /// active media session (app, state; title only if the user allows it on
    /// the lock screen) and send it play, pause, next, previous and seek over
    /// choragusd's `media-control/` socket. Restricted so an app can't watch
    /// what others play or steer them (atrium-player-pip-keys.md §4).
    #[serde(rename = "media-control")]
    pub media_control: Option<bool>,
    /// The USB sticks served for the session (Forum's bar): list them, hear
    /// one come and go, and eject one, over dispensatord's `removable-media/`
    /// socket (device-assignment.md §6.6). It reads no file on them: that is
    /// the mount, which the session's user owns. Restricted.
    #[serde(rename = "removable-media")]
    pub removable_media: Option<bool>,
    /// Lock the screen (Forum's bar, docs/spec/lock-screen.md): ask
    /// ostiarius, over its `ostiarius-lock/` socket, to lock the session.
    /// That socket takes `lock` and nothing else; unlocking is the lock
    /// screen's alone. Restricted.
    #[serde(rename = "session-lock")]
    pub session_lock: Option<bool>,
    /// Every device on the machine, who has it, and why one has none, over
    /// dispensatord's `device-list/` socket (device-assignment.md §6.10):
    /// Curia's Devices page. Hardware ids identify the machine, so it is
    /// restricted.
    #[serde(rename = "device-list")]
    pub device_list: Option<bool>,
    /// The monitors (mode, UI size, arrangement, mirroring), the system text
    /// size and light/dark, over forum-wm's `display-settings/` socket
    /// (curia.md §11). Restricted to the settings app.
    #[serde(rename = "display-settings")]
    pub display_settings: Option<bool>,
    /// Whether the machine is online, over Wi-Fi or a cable, metered, and the
    /// Wi-Fi signal (atrium-net.md §7.1), over atrium-netconf's `network-read/`
    /// socket. No addresses and no network names.
    #[serde(rename = "network-read")]
    pub network_read: Option<bool>,
    /// The interfaces, their addresses and routes (atrium-net.md §7.1), over
    /// `network-details/`.
    #[serde(rename = "network-details")]
    pub network_details: Option<bool>,
    /// Join, leave and forget Wi-Fi networks and change their settings, and the
    /// name of the one in use (atrium-net.md §7.1), over `network-wifi/`.
    /// Passphrases pass through to aura-keys and are kept nowhere else.
    #[serde(rename = "network-wifi")]
    pub network_wifi: Option<bool>,
    /// The Wi-Fi networks around (names, security, signal; never BSSIDs) over
    /// `wifi-nearby/` (atrium-net.md §7.1). They tell where the machine is, so
    /// this is its own capability with its own consent line.
    #[serde(rename = "wifi-nearby")]
    pub wifi_nearby: Option<bool>,
    /// Change how the machine is set up on the network (Wi-Fi country; static
    /// addresses and DNS servers later) over `network-configure/`
    /// (atrium-net.md §7.1). Restricted to the settings app.
    #[serde(rename = "network-configure")]
    pub network_configure: Option<bool>,
    /// Which VPN tunnels there are and whether each is up (vpn.md §7.2),
    /// over atrium-crypta-ctl's `vpn-read/` socket: names, kind, state and
    /// scope; never addresses, gateways or keys.
    #[serde(rename = "vpn-read")]
    pub vpn_read: Option<bool>,
    /// Connect and disconnect the saved tunnels (vpn.md §7.4, the bar's
    /// item), over `vpn-use/`.
    #[serde(rename = "vpn-use")]
    pub vpn_use: Option<bool>,
    /// Add, import, change and remove tunnels (vpn.md §7.3), over
    /// `vpn-configure/`. Restricted to the settings app.
    #[serde(rename = "vpn-configure")]
    pub vpn_configure: Option<bool>,
    /// Open a captive portal's sign-in window (atrium-net.md §8.1): a
    /// fetcher on the network's own DNS that may reach private addresses
    /// (`OpenPortalFetcher`). Restricted to the Navigator.
    #[serde(rename = "network-portal")]
    pub network_portal: Option<bool>,
    /// navigatord's page socket (`navigator-page/`, navigator-ui.md §2.1):
    /// the Navigator's doc-viewer child redeems a page's one-shot ticket
    /// there for its recording, and can do nothing else on it. Restricted
    /// to that child's bundle.
    #[serde(rename = "navigator-page")]
    pub navigator_page: Option<bool>,
    /// The Navigator's broker, navigatord, jailed as the Navigator app
    /// (navigator-ui.md §2.3a): the sockets it serves (`navigator/` for its
    /// UI, `navigator-page/` for page tickets) and the ones it uses
    /// (frescod's `fresco-chrome/` and `fresco-activation/`, `limen/`,
    /// `portcullis/` for its converter and fetcher jails, `arca/` and
    /// `arca-courier/`). Restricted to the Navigator's bundle.
    #[serde(rename = "navigator-broker")]
    pub navigator_broker: Option<bool>,
    /// Forum's notification shelf (tabula.md §5.5): frescod's
    /// `fresco-activation/`, where it has a press on a toast's action
    /// granted to the app that posted it. Restricted to the shelf.
    #[serde(rename = "notification-shelf")]
    pub notification_shelf: Option<bool>,
    /// The file manager's standing grant (device-assignment.md §4.8): every
    /// served stick, read-write, in its own jail at `/media/<part>`, for as
    /// long as the jail runs. Implies the `removable-media/` socket (it asks
    /// for the grant there). Restricted to the file manager; every other app
    /// asks the system picker for one file or folder.
    #[serde(rename = "removable-files")]
    pub removable_files: Option<bool>,
    /// The system file picker (scrinium.md §4): serve Limen's `picker` role
    /// and ask dispensatord, over `removable-media/`, to put the folder the
    /// user picked into the jail of the app it picked for. It reads nothing
    /// by itself (that is `removable-files`). Restricted to Scrinium.
    #[serde(rename = "file-picker")]
    pub file_picker: Option<bool>,
    /// The person's own files (homes.md §2, scrinium.md §9 H1): their
    /// Documents, Downloads, Pictures, Music and Videos, read-write, in the
    /// jail at `/atrium/home/<folder>`, through the person's `files-<person>`
    /// group. Restricted to the file manager; every other app gets files the
    /// person picks, one at a time.
    #[serde(rename = "home-files")]
    pub home_files: Option<bool>,
    /// The terminal (homes.md §4): it shows apps' consoles, and asks
    /// portcullisd for another tab or window in an app it already has a
    /// console in. Restricted to the system terminal.
    pub consoles: Option<bool>,
    /// The settings app's Apps page (curia.md §13): list each installed
    /// app's access, remove a person's grant, and approve an app after a
    /// press frescod confirms, over portcullisd's socket. Restricted to the
    /// settings app.
    #[serde(rename = "app-grants")]
    pub app_grants: Option<bool>,
    /// A mail app's attachments (mail.md §8.2): hand portcullisd a sealed,
    /// read-only memory file with a press, to open in the person's default
    /// app for its type (`OpenAttachment`). Never a path, never a program.
    #[serde(rename = "open-attachments")]
    pub open_attachments: Option<bool>,
    #[serde(rename = "calendar-updates")]
    pub calendar_updates: Option<bool>,
    /// The person's workspaces (homes.md §5): list, make, change, stop and
    /// delete them, and open their terminals, over portcullisd's socket.
    /// Restricted to the Workspaces app.
    pub workspaces: Option<bool>,
    /// An IDE (homes.md §5.3, W6): list the person's workspaces, get the
    /// `work` of one the person picks in it (a press) at `/work/<name>`, and
    /// run commands in that workspace's jail as its uid, over portcullisd's
    /// socket. Not restricted: every pick is the person's press.
    #[serde(rename = "workspace-exec")]
    pub workspace_exec: Option<bool>,
    /// Bluetooth's settings (bluetooth.md §13): power, scan, pair (drawing
    /// the pairing prompts), connect and forget devices, over vinculumd's
    /// `bluetooth-control/` socket. Restricted to the settings app and the
    /// Forum bar.
    #[serde(rename = "bluetooth-control")]
    pub bluetooth_control: Option<bool>,
    /// A status item in Forum's bar (forum-status-items.md): an icon and a
    /// menu the bar draws for this app, over forum-wm's `forum-status/`
    /// socket. The app never draws in the bar.
    #[serde(rename = "status-item")]
    pub status_item: Option<bool>,
    /// Ask Forum for a picture of the screen (screenshot.md §3.2), over
    /// forum-wm's `forum-capture/` socket. Each picture is the person's
    /// press on Forum's own overlay, which names this app; the app never
    /// reads the screen.
    #[serde(rename = "screen-capture")]
    pub screen_capture: Option<bool>,
    /// Ring alarms (clock.md §5): Praeco's alarm post, which sounds, stays
    /// until Stop or Snooze and passes quiet hours, over praecod's
    /// `praeco-alarm/` socket. Praeco takes an alarm only in its shape
    /// (due now, once, a few an hour); the person grants it.
    pub alarms: Option<bool>,
    /// Show and answer ringing alarms (clock.md §5): praecod's
    /// `praeco-alarm/` socket, where praecod knows the lock screen by the
    /// launch registry and takes its Stop or Snooze while the seat is
    /// locked. Restricted to the lock screen (Vestibulum).
    #[serde(rename = "alarm-surface")]
    pub alarm_surface: Option<bool>,
    /// The person's printers (printing.md §6.4): add, identify, rename,
    /// share and remove them, and see and clear print history, over
    /// prelumd's `print/` socket. Restricted to the settings app.
    #[serde(rename = "printers-configure")]
    pub printers_configure: Option<bool>,
    /// The backup service (backup.md §14): horreumd's `horreum/` socket,
    /// where horreumd knows Settings and Files by the launch registry
    /// (delete a version from Settings, restore one into a new folder from
    /// Files, each confirmed on Sigillum's sheet), and dispensatord lets
    /// its holder list backup disks and choose which persona goes to one.
    /// Restricted to Settings and Files.
    pub backups: Option<bool>,
    /// What each of the person's apps uses, and quitting one
    /// (system-monitor.md §2): portcullisd's own socket, where `Usage` and
    /// `QuitApp` serve System Monitor only when the system policy grants
    /// its installed manifest. Restricted to System Monitor.
    #[serde(rename = "app-usage")]
    pub app_usage: Option<bool>,
    /// The persona's Pictures folder, read-only (photos.md §2.3): mounted
    /// at `/atrium/home/Pictures` through the persona's files group, and
    /// nothing else of the home. What changes a picture goes through Files.
    /// The person grants it.
    pub pictures: Option<bool>,
    /// The persona's Music folder, read-only (music.md §2): mounted at
    /// `/atrium/home/Music` as `pictures` is, and nothing else of the home.
    /// The person grants it.
    pub music: Option<bool>,
    /// An output device driver (vinculum-audio): add an output to choragusd
    /// and read that output's mix over `audio-device/`. It hears no app's
    /// own samples and sets no app's level (lyra-external-device.md).
    #[serde(rename = "audio-device")]
    pub audio_device: Option<bool>,
    /// Fetch URLs through the system's jailed fetcher, Nuntius
    /// (docs/spec/nuntius.md §2): portcullisd starts a fetcher of the app's
    /// own on request and hands it the channel. No raw sockets: the address
    /// rule (no LAN, loopback or metadata endpoint), TLS and the caps are the
    /// fetcher's. An app that needs raw sockets asks for `network` instead,
    /// and the user sees the difference.
    #[serde(rename = "net-fetch")]
    pub net_fetch: Option<bool>,
    /// ★ Narrow the fetcher to these sites (nuntius.md §4): host names,
    /// exact (`example.com`) or every name below one (`*.example.com`).
    /// Absent: unrestricted. Only takes away, so it asks no consent; a list
    /// that does not parse refuses the fetcher rather than run it unlimited.
    #[serde(rename = "net-fetch-sites")]
    pub net_fetch_sites: Option<Vec<String>>,
    /// Play protected (DRM) media: portcullisd starts a content decryption
    /// module of the app's own (`OpenCdm`, docs/spec/hospes.md §3) in a jail
    /// of its own, as its own uid, with a store per site the app plays from.
    /// The app never gets the module, its library or its store. Asks consent:
    /// the module is a binary nobody here can read.
    #[serde(rename = "protected-media")]
    pub protected_media: Option<bool>,
    /// Limen roles the app may ask to embed (app-composition.md §3, C7):
    /// `embeds = ["picker", "doc-viewer"]`. Each is a consent line.
    pub embeds: Option<Vec<String>>,
    /// The system's decoders the app calls (app-composition.md C6,
    /// dev-tools.md §3.5): `decoders = ["image"]`. Each runs in a jail of
    /// its own with no capability, as the system's uid, never the app's
    /// (portcullisd's `SystemWorker`), so it asks no consent.
    pub decoders: Option<Vec<String>>,
    /// Arca's API for the app's own items (app-composition.md §3, C8): it
    /// keeps secrets in Arca and reads back only its own. Asks consent.
    pub arca: Option<bool>,
    /// Open endpoint-bound HTTPS and mail couriers under the app's identity.
    #[serde(rename = "arca-courier")]
    pub arca_courier: Option<bool>,
    /// ★ The system call filter class the app's jail gets
    /// (docs/spec/jail-sysfil.md §5): a profile name from the `[sysfil]`
    /// section of jaild's policy, e.g. `renderer`. Absent: `networked` if the
    /// app has a `network` capability, `app` otherwise. `terminal` (exec,
    /// tty control) is restricted and asks for consent; the others only
    /// narrow what the app can call.
    pub syscalls: Option<String>,
    /// ★ Input from frescod (atrium-input.md §6, fresco-capabilities.md §3),
    /// written `input.gamepad = true` etc. Keyboard and pointer come with
    /// `graphics`; frescod enforces the rest per app from the user's grant.
    pub input: Option<InputCaps>,
    /// Unknown / future keys. Validator warns; doesn't reject.
    #[serde(flatten)]
    pub extra:      BTreeMap<String, toml::Value>,
}

impl Capabilities {
    /// Does this declare no capability at all, not even one set to false
    /// or a key this schema does not know? A system worker
    /// (portcullis_ipc::SYSTEM_WORKERS) must, since it runs for any app
    /// that names it. Judged on the serialized form, so a field added
    /// later counts without this list knowing it; a form that cannot be
    /// serialized declares something.
    pub fn declares_nothing(&self) -> bool {
        matches!(toml::Value::try_from(self), Ok(toml::Value::Table(t)) if t.is_empty())
    }

    /// Read with [`PERSON_GRANTABLE`].
    /// The system-only capabilities this asks for (homes.md §4, decision
    /// H5): an app holding any of them is part of the system, whose files
    /// are not the person's to edit by hand, so it has no console.
    pub fn system_only(&self) -> Vec<&'static str> {
        self.system_only_table().into_iter().filter(|(_, v)| *v == Some(true)).map(|(n, _)| n).collect()
    }

    /// Every system-only capability's name, held or not.
    pub fn system_only_names() -> Vec<&'static str> {
        Capabilities::default().system_only_table().into_iter().map(|(n, _)| n).collect()
    }

    fn system_only_table(&self) -> [(&'static str, Option<bool>); 40] {
        [
            ("window-management", self.window_management), ("forum-control", self.forum_control),
            ("app-launch", self.app_launch), ("audio-control", self.audio_control),
            ("media-control", self.media_control), ("removable-media", self.removable_media),
            ("session-lock", self.session_lock), ("device-list", self.device_list),
            ("display-settings", self.display_settings), ("network-details", self.network_details),
            ("network-wifi", self.network_wifi), ("wifi-nearby", self.wifi_nearby),
            ("network-configure", self.network_configure), ("vpn-use", self.vpn_use), ("vpn-configure", self.vpn_configure), ("navigator-page", self.navigator_page),
            ("navigator-broker", self.navigator_broker), ("notification-shelf", self.notification_shelf),
            ("removable-files", self.removable_files), ("file-picker", self.file_picker),
            ("home-files", self.home_files), ("consoles", self.consoles), ("app-grants", self.app_grants), ("open-attachments", self.open_attachments), ("calendar-updates", self.calendar_updates), ("workspaces", self.workspaces), ("bluetooth-control", self.bluetooth_control), ("status-item", self.status_item), ("screen-capture", self.screen_capture), ("alarms", self.alarms), ("alarm-surface", self.alarm_surface), ("printers-configure", self.printers_configure), ("backups", self.backups), ("app-usage", self.app_usage), ("pictures", self.pictures), ("music", self.music),
            ("audio-device", self.audio_device), ("net-fetch", self.net_fetch),
            ("protected-media", self.protected_media), ("network-portal", self.network_portal),
        ]
    }

    /// The system-only capabilities that make an app part of the system,
    /// so it has no console (homes.md §4, H5): `system_only` less what an
    /// ordinary app may be granted by its person for its own use (a bar
    /// item, asking for a screenshot), which says nothing about the app
    /// being the system's.
    pub fn part_of_system(&self) -> Vec<&'static str> {
        self.system_only().into_iter()
            .filter(|n| !PERSON_GRANTABLE.iter().any(|(g, c)| g == n && *c == Console::Kept))
            .collect()
    }

    /// The restricted capabilities this asks for (curia.md §13): only the
    /// system policy grants them, never a person from Settings. The
    /// system-only set less what a person may allow an ordinary app
    /// (`net-fetch`, `protected-media`, `status-item`, `screen-capture`,
    /// `alarms`, `pictures`), plus the
    /// validator's other restricted keys.
    pub fn restricted(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = self.system_only().into_iter()
            .filter(|n| !PERSON_GRANTABLE.iter().any(|(g, _)| g == n))
            .collect();
        let more = [
            ("tessera-cas-read", self.tessera_cas_read), ("usb-hid", self.usb_hid),
            ("audio-monitor", self.audio_monitor),
            ("input.raw_hid", self.input.and_then(|i| i.raw_hid)),
            ("input.system_keys", self.input.and_then(|i| i.system_keys)),
        ];
        out.extend(more.into_iter().filter(|(_, v)| *v == Some(true)).map(|(n, _)| n));
        if self.syscalls.as_deref() == Some("terminal") {
            out.push("syscalls = terminal");
        }
        // Starts programs from its bundle: the GPU executor's class, for
        // that system bundle alone.
        if self.syscalls.as_deref() == Some("gpu-executor") {
            out.push("syscalls = gpu-executor");
        }
        // GPU driver calls, which act on any buffer, syncobj or queue
        // descriptor the jail holds or is passed: the device executor's
        // classes, for that system bundle alone.
        if self.syscalls.as_deref() == Some("gpu-client") {
            out.push("syscalls = gpu-client");
        }
        if self.syscalls.as_deref() == Some("gpu-device-executor") {
            out.push("syscalls = gpu-device-executor");
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GpuPreferenceCap {
    Auto,
    HighPerformance,
    LowPower,
}

impl GpuPreferenceCap {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::HighPerformance => "high-performance",
            Self::LowPower => "low-power",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GpuCaps {
    pub access: bool,
    #[serde(default)]
    pub preference: Option<GpuPreferenceCap>,
}

/// `[capabilities] input.*` (fresco-capabilities.md §3). Underscored as
/// atrium-input.md §6 writes them; the kebab spelling the other keys use is
/// accepted too.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputCaps {
    /// Implied by `graphics`; written for clarity only.
    pub keyboard: Option<bool>,
    /// Implied by `graphics`; written for clarity only.
    pub pointer: Option<bool>,
    /// Game controller events while the app's window has focus. No prompt.
    pub gamepad: Option<bool>,
    /// Claim a controller so it stays with the app when focus moves. Asks.
    #[serde(alias = "gamepad-exclusive")]
    pub gamepad_exclusive: Option<bool>,
    /// Hide the cursor and take relative motion while focused. Asks.
    #[serde(alias = "pointer-lock")]
    pub pointer_lock: Option<bool>,
    /// Raw reports from a named HID device. Restricted.
    #[serde(alias = "raw-hid")]
    pub raw_hid: Option<bool>,
    /// System shortcuts (Cmd-Tab and the like). Never granted to apps: the
    /// window manager has them through `window-management`.
    #[serde(alias = "system-keys")]
    pub system_keys: Option<bool>,
}

impl InputCaps {
    fn merge(base: Option<InputCaps>, ovr: Option<InputCaps>) -> Option<InputCaps> {
        match (base, ovr) {
            (None, o) => o,
            (b, None) => b,
            (Some(b), Some(o)) => Some(InputCaps {
                keyboard:          o.keyboard.or(b.keyboard),
                pointer:           o.pointer.or(b.pointer),
                gamepad:           o.gamepad.or(b.gamepad),
                gamepad_exclusive: o.gamepad_exclusive.or(b.gamepad_exclusive),
                pointer_lock:      o.pointer_lock.or(b.pointer_lock),
                raw_hid:           o.raw_hid.or(b.raw_hid),
                system_keys:       o.system_keys.or(b.system_keys),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkCap {
    None,
    Loopback,
    Full,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FontsCap {
    pub mode:  String,        /* "read-only" today */
    pub paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupSection {
    pub command:      String,
    pub timeout:      Option<String>,           /* duration like "120s" */
    pub capabilities: Option<Capabilities>,     /* overrides on top of runtime */
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcesSection {
    pub memory: Option<String>,                 /* "512M", "2G" */
    pub cpu:    Option<u32>,                    /* percent of one core */
    pub files:  Option<u32>,
    /// Size of the app's overlay volume — everything it can write, since the
    /// app tree itself is mounted read-only (`portcullis.md` §4.2). Same size
    /// strings as `memory`. Absent = 1 GiB; accepted range 64M-8G, clamped
    /// with a message outside it (`portcullis_overlay::MAX_QUOTA_BYTES`
    /// records why 8G). This is a quota, not an allocation: an unused
    /// overlay costs its metadata, about 15 MiB.
    ///
    /// Unlike its siblings here, this field IS enforced — it becomes the
    /// overlay volume's whole-filesystem quota, and the jail's `df` reports
    /// it. `memory`, `cpu` and `files` are still declarations that nothing
    /// reads yet.
    pub storage: Option<String>,
    /// ★ How the memory federation budgets this app's ONE-SHOT jails
    /// (portcullis.md §6.5.2e): as one pool whose share does not grow with
    /// its membership. Read by `memfed --pools-from <apps dir>`; absent = the
    /// app's ephemeral jails are not pooled from its manifest.
    pub pool: Option<PoolSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolSection {
    /// The pool's weight in the federation's water-fill (> 0).
    pub weight: f64,
    /// Protected minimum for the whole pool, a size string ("256M").
    pub floor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisionSection {
    pub restart:    Option<RestartPolicy>,
    #[serde(rename = "keep-alive")]
    pub keep_alive: Option<bool>,
    pub instances:  Option<InstancesPolicy>,
}

/// `[background]`. Only `resident` exists today; the other lifecycle classes
/// of insula.md §11 are refused as unknown keys until they are built.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundSection {
    pub resident: Option<ResidentSection>,
}

/// `[background.resident]`: runs while the person is signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResidentSection {
    pub start:   ResidentStart,
    /// Absent = `on-failure`.
    #[serde(default)]
    pub restart: ResidentRestart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResidentStart {
    /// Opened at the person's sign-in, if they allowed it.
    SignIn,
    /// Opened only by the person, then kept running until quit.
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResidentRestart {
    /// A non-zero exit or a signal restarts it (with the burst limit).
    #[default]
    OnFailure,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    Never,
    OnCrash,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstancesPolicy {
    Single,
    Multi,
}

impl Manifest {
    /// Parse + return a typed `Manifest`. No validation rules
    /// applied at this stage — call `validate()` for that.
    pub fn from_str(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    /// `[background.resident]`, if the app asks to run in the background.
    pub fn resident(&self) -> Option<ResidentSection> {
        self.background.as_ref().and_then(|b| b.resident)
    }

    /// The `listen` ports the app asks for (background-apps.md §4.1).
    pub fn listen(&self) -> &[crate::network::Listen] {
        self.capabilities.network.as_ref().and_then(|n| n.grants())
            .map(|g| g.listen.as_slice()).unwrap_or(&[])
    }

    /// The entry path, resolved canonically: `[bundle].entry` if present, else the
    /// legacy `[app].entry`. Consumers should call this rather than reading either
    /// field directly (atrium-bundle-format.md §4).
    pub fn entry(&self) -> &str {
        self.bundle.as_ref()
            .and_then(|b| b.entry.as_deref())
            .unwrap_or(&self.app.entry)
    }

    /// Every program the manifest names: the entry (both spellings), the
    /// workers', the pinned roles' and the settings pane's, and
    /// `[app].commands`. A bundle's `bin/` holds these and nothing else.
    pub fn programs(&self) -> Vec<&str> {
        let mut v = vec![self.entry(), self.app.entry.as_str()];
        v.extend(self.workers.iter().map(|w| w.entry.as_str()));
        if let Some(r) = &self.roles {
            v.extend(r.pinned.as_ref().map(|p| p.entry.as_str()));
            v.extend(r.app_settings.as_ref().map(|p| p.entry.as_str()));
        }
        v.extend(self.app.commands.iter().map(String::as_str));
        v
    }

    /// Whether the manifest declares an advisory Game Mode hint (`[app].category = "game"`
    /// or `[performance].profile = "interactive-realtime"`). Advisory only: never
    /// grants capabilities or bypasses user consent (game-mode.md §2.3).
    pub fn has_game_hint(&self) -> bool {
        self.app.category.as_deref() == Some("game")
            || self.performance.as_ref().and_then(|p| p.profile.as_deref()) == Some("interactive-realtime")
    }
}

/// Merge `override_caps` over `base`, field by field. Any field set
/// in the override wins; otherwise the base value carries through.
/// List-shaped fields (filesystem, fonts.paths) replace wholesale —
/// override wins as a complete set, not as an addition. Spec §3.4
/// "two-phase capabilities" treats overrides as bidirectional, so a
/// setup phase can equally well *drop* a runtime capability.
pub fn merge_capabilities(base: &Capabilities, ovr: &Capabilities) -> Capabilities {
    Capabilities {
        graphics:         ovr.graphics.clone().or_else(|| base.graphics.clone()),
        gpu:              ovr.gpu.or(base.gpu),
        clipboard:        ovr.clipboard.or(base.clipboard),
        notify:           ovr.notify.or(base.notify),
        open_uri:         ovr.open_uri.or(base.open_uri),
        audio:            ovr.audio.or(base.audio),
        filesystem:       ovr.filesystem.clone().or_else(|| base.filesystem.clone()),
        network:          ovr.network.clone().or(base.network.clone()),
        fonts:            ovr.fonts.clone().or_else(|| base.fonts.clone()),
        tessera_cas_read: ovr.tessera_cas_read.or(base.tessera_cas_read),
        usb_hid:          ovr.usb_hid.or(base.usb_hid),
        camera:           ovr.camera.or(base.camera),
        microphone:       ovr.microphone.or(base.microphone),
        audio_monitor:    ovr.audio_monitor.or(base.audio_monitor),
        window_management: ovr.window_management.or(base.window_management),
        forum_control:    ovr.forum_control.or(base.forum_control),
        app_launch:       ovr.app_launch.or(base.app_launch),
        audio_control:    ovr.audio_control.or(base.audio_control),
        media_control:    ovr.media_control.or(base.media_control),
        removable_media:  ovr.removable_media.or(base.removable_media),
        session_lock:     ovr.session_lock.or(base.session_lock),
        device_list:      ovr.device_list.or(base.device_list),
        display_settings: ovr.display_settings.or(base.display_settings),
        network_read: ovr.network_read.or(base.network_read),
        network_details: ovr.network_details.or(base.network_details),
        network_wifi: ovr.network_wifi.or(base.network_wifi),
        wifi_nearby: ovr.wifi_nearby.or(base.wifi_nearby),
        network_configure: ovr.network_configure.or(base.network_configure),
        vpn_read: ovr.vpn_read.or(base.vpn_read),
        vpn_use: ovr.vpn_use.or(base.vpn_use),
        vpn_configure: ovr.vpn_configure.or(base.vpn_configure),
        navigator_page:   ovr.navigator_page.or(base.navigator_page),
        navigator_broker: ovr.navigator_broker.or(base.navigator_broker),
        notification_shelf: ovr.notification_shelf.or(base.notification_shelf),
        removable_files:  ovr.removable_files.or(base.removable_files),
        file_picker:      ovr.file_picker.or(base.file_picker),
        home_files:       ovr.home_files.or(base.home_files),
        consoles:         ovr.consoles.or(base.consoles),
        app_grants:       ovr.app_grants.or(base.app_grants),
        calendar_updates: ovr.calendar_updates.or(base.calendar_updates),
        open_attachments: ovr.open_attachments.or(base.open_attachments),
        workspaces:       ovr.workspaces.or(base.workspaces),
        workspace_exec:   ovr.workspace_exec.or(base.workspace_exec),
        bluetooth_control: ovr.bluetooth_control.or(base.bluetooth_control),
        status_item:      ovr.status_item.or(base.status_item),
        screen_capture:   ovr.screen_capture.or(base.screen_capture),
        alarms:           ovr.alarms.or(base.alarms),
        alarm_surface:    ovr.alarm_surface.or(base.alarm_surface),
        printers_configure: ovr.printers_configure.or(base.printers_configure),
        backups:          ovr.backups.or(base.backups),
        app_usage:        ovr.app_usage.or(base.app_usage),
        pictures:         ovr.pictures.or(base.pictures),
        music:            ovr.music.or(base.music),
        audio_device:     ovr.audio_device.or(base.audio_device),
        net_fetch:        ovr.net_fetch.or(base.net_fetch),
        net_fetch_sites:  ovr.net_fetch_sites.clone().or_else(|| base.net_fetch_sites.clone()),
        protected_media:  ovr.protected_media.or(base.protected_media),
        network_portal:   ovr.network_portal.or(base.network_portal),
        embeds:           ovr.embeds.clone().or_else(|| base.embeds.clone()),
        decoders:         ovr.decoders.clone().or_else(|| base.decoders.clone()),
        arca:             ovr.arca.or(base.arca),
        arca_courier:     ovr.arca_courier.or(base.arca_courier),
        syscalls:         ovr.syscalls.clone().or_else(|| base.syscalls.clone()),
        input:            InputCaps::merge(base.input, ovr.input),
        extra:            {
            let mut e = base.extra.clone();
            for (k, v) in &ovr.extra { e.insert(k.clone(), v.clone()); }
            e
        },
    }
}

#[cfg(test)]
mod bundle_tests {
    use super::*;

    const WITH_BUNDLE: &str = r#"
[app]
id = "org.atrium.edit"
name = "Edit"
version = "1.0.0"
entry = "bin/legacy"
sdk-version = "1.x"
[bundle]
form = "native"
arches = ["aarch64-freebsd", "aarch64-darwin"]
entry = "bin/atrium-edit"
[capabilities]
graphics = "fresco"
"#;

    #[test]
    fn bundle_section_parses_and_entry_resolves_canonically() {
        let m = Manifest::from_str(WITH_BUNDLE).expect("parse");
        let b = m.bundle.as_ref().expect("bundle");
        assert_eq!(b.form, BundleForm::Native);
        assert_eq!(b.arches, ["aarch64-freebsd", "aarch64-darwin"]);
        assert_eq!(m.app.sdk_version.as_deref(), Some("1.x"));
        // [bundle].entry wins over the legacy [app].entry.
        assert_eq!(m.entry(), "bin/atrium-edit");
    }

    #[test]
    fn entry_falls_back_to_app_entry_without_bundle() {
        // A manifest with no [bundle] (the forum apps' shape) resolves [app].entry.
        let m = Manifest::from_str(
            "[app]\nid=\"x\"\nname=\"X\"\nversion=\"1\"\nentry=\"bin/x\"\n").expect("parse");
        assert!(m.bundle.is_none());
        assert_eq!(m.entry(), "bin/x");
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn declares_nothing_counts_every_key() {
        let caps = |t: &str| -> Capabilities { toml::from_str(t).expect("caps parse") };
        assert!(Capabilities::default().declares_nothing());
        assert!(caps("").declares_nothing());
        assert!(!caps("clipboard = false").declares_nothing(), "a key set to false is still declared");
        assert!(!caps("network = \"full\"").declares_nothing());
        assert!(!caps("decoders = []").declares_nothing());
        assert!(!caps("a-key-from-later = true").declares_nothing(), "an unknown key counts");
    }

    #[test]
    fn the_classes_that_start_programs_are_restricted() {
        let caps = |t: &str| -> Capabilities { toml::from_str(t).expect("caps parse") };
        assert_eq!(caps("syscalls = \"gpu-executor\"").restricted(), vec!["syscalls = gpu-executor"]);
        assert_eq!(caps("syscalls = \"terminal\"").restricted(), vec!["syscalls = terminal"]);
        assert_eq!(caps("syscalls = \"gpu-client\"").restricted(), vec!["syscalls = gpu-client"]);
        assert_eq!(caps("syscalls = \"gpu-device-executor\"").restricted(), vec!["syscalls = gpu-device-executor"]);
        assert!(caps("syscalls = \"renderer\"").restricted().is_empty());
        assert!(caps("syscalls = \"shader-compiler\"").restricted().is_empty());
    }

    #[test]
    fn app_usage_is_restricted_to_the_system_policy() {
        let caps: Capabilities = toml::from_str("app-usage = true").expect("caps parse");
        assert_eq!(caps.app_usage, Some(true));
        assert!(caps.restricted().contains(&"app-usage"), "only the system policy grants it");
        assert!(caps.part_of_system().contains(&"app-usage"), "System Monitor has no console");
    }

    #[test]
    fn screen_capture_is_a_person_s_grant_not_restricted() {
        let caps: Capabilities = toml::from_str("screen-capture = true").expect("caps parse");
        assert_eq!(caps.screen_capture, Some(true));
        assert!(caps.system_only().contains(&"screen-capture"));
        assert!(!caps.restricted().contains(&"screen-capture"), "a person may allow it, as for status-item");
        assert!(caps.part_of_system().is_empty(), "it doesn't cost the app its console");
        let both: Capabilities = toml::from_str("screen-capture = true\nstatus-item = true\nwindow-management = true").expect("caps parse");
        assert_eq!(both.part_of_system(), vec!["window-management"]);
    }

    #[test]
    fn every_system_only_name_is_restricted_or_person_grantable_once() {
        let names = Capabilities::system_only_names();
        for (g, _) in PERSON_GRANTABLE {
            assert_eq!(PERSON_GRANTABLE.iter().filter(|(n, _)| n == g).count(), 1, "{g} listed twice");
            assert!(names.contains(g), "{g} is not a system-only capability");
        }
        let mut seen = std::collections::BTreeSet::new();
        for n in &names {
            assert!(seen.insert(*n), "{n} twice in the system-only table");
            let caps: Capabilities = toml::from_str(&format!("{n} = true")).expect("caps parse");
            let person = PERSON_GRANTABLE.iter().find(|(g, _)| g == n);
            assert_eq!(caps.restricted().contains(n), person.is_none(), "{n}: restricted unless person-grantable");
            let keeps = matches!(person, Some((_, Console::Kept)));
            assert_eq!(caps.part_of_system().contains(n), !keeps, "{n}: console as PERSON_GRANTABLE says");
        }
    }

    #[test]
    fn alarms_are_a_person_s_grant_and_the_lock_screen_s_surface_is_restricted() {
        let caps: Capabilities = toml::from_str("alarms = true").expect("caps parse");
        assert!(!caps.restricted().contains(&"alarms"), "a person allows it on the install sheet (clock.md §5)");
        assert!(caps.part_of_system().is_empty(), "Clock keeps its console for `clock`");
        let lock: Capabilities = toml::from_str("alarm-surface = true").expect("caps parse");
        assert_eq!(lock.restricted(), vec!["alarm-surface"]);
        assert_eq!(lock.part_of_system(), vec!["alarm-surface"]);
    }

    #[test]
    fn override_adds_network_keeps_runtime_clipboard() {
        let mut base = Capabilities::default();
        base.clipboard = Some(true);
        let mut ovr = Capabilities::default();
        ovr.network = Some(crate::network::NetworkSpec::Mode(NetworkCap::Full));
        let m = merge_capabilities(&base, &ovr);
        assert_eq!(m.clipboard, Some(true));
        assert_eq!(m.network.as_ref().map(|n| n.mode()), Some(NetworkCap::Full));
    }

    #[test]
    fn override_can_drop_network() {
        /* Bidirectional: setup phase deliberately strips runtime's
         * loopback in favor of "no network at all" during setup. */
        let mut base = Capabilities::default();
        base.network = Some(crate::network::NetworkSpec::Mode(NetworkCap::Loopback));
        let mut ovr = Capabilities::default();
        ovr.network = Some(crate::network::NetworkSpec::Mode(NetworkCap::None));
        let m = merge_capabilities(&base, &ovr);
        assert_eq!(m.network.as_ref().map(|n| n.mode()), Some(NetworkCap::None));
    }

    #[test]
    fn override_filesystem_replaces_wholesale() {
        let mut base = Capabilities::default();
        base.filesystem = Some(vec!["~/Documents".into()]);
        let mut ovr = Capabilities::default();
        ovr.filesystem = Some(vec!["~/Downloads".into()]);
        let m = merge_capabilities(&base, &ovr);
        assert_eq!(m.filesystem, Some(vec!["~/Downloads".to_string()]));
    }
}

#[cfg(test)]
mod pool_tests {
    const POOLED: &str = r#"
[app]
id = "org.atrium.navigator.converter"
name = "Navigator converter"
version = "1"
entry = "bin/prerender"
[resources]
memory = "4G"
cpu = 100
[resources.pool]
weight = 1.5
floor = "256M"
"#;

    #[test]
    fn a_pool_parses_and_validates() {
        let m = crate::Manifest::from_str(POOLED).unwrap();
        let r = m.resources.as_ref().unwrap();
        let p = r.pool.as_ref().unwrap();
        assert_eq!((p.weight, p.floor.as_deref(), r.cpu), (1.5, Some("256M"), Some(100)));
        assert!(crate::validate(&m).errors.is_empty(), "{:?}", crate::validate(&m).errors);
    }

    #[test]
    fn a_bad_pool_is_a_validation_error() {
        for (bad, what) in [("weight = 0.0", "weight"), ("weight = -1.0", "weight"),
                            ("weight = 1.0\nfloor = \"lots\"", "floor")] {
            let t = POOLED.replace("weight = 1.5\nfloor = \"256M\"", bad);
            let m = crate::Manifest::from_str(&t).unwrap();
            let errs = crate::validate(&m).errors;
            assert!(errs.iter().any(|e| e.contains("[resources.pool]") && e.contains(what)), "{bad}: {errs:?}");
        }
        // An unknown key is a parse error (deny_unknown_fields), not ignored.
        assert!(crate::Manifest::from_str(&POOLED.replace("floor = \"256M\"", "flor = \"256M\"")).is_err());
    }
    #[test]
    fn gpu_capabilities_require_a_known_access_flag() {
        assert!(toml::from_str::<crate::Capabilities>("gpu.scanout = true").is_err());
        let caps: crate::Capabilities = toml::from_str("gpu.access = true").unwrap();
        assert!(caps.gpu.unwrap().access);
        assert_eq!(caps.gpu.unwrap().preference, None);

        let hp: crate::Capabilities =
            toml::from_str("gpu.access = true\ngpu.preference = \"high-performance\"").unwrap();
        assert_eq!(
            hp.gpu.unwrap().preference.map(|p| p.as_str()),
            Some("high-performance")
        );
        assert!(
            toml::from_str::<crate::Capabilities>(
                "gpu.access = true\ngpu.preference = \"warp-speed\""
            )
            .is_err()
        );
    }

    const GAME: &str = r#"
[app]
id = "org.example.game"
name = "Game"
version = "1"
entry = "bin/game"
[capabilities]
graphics = "fresco"
input.gamepad = true
input.gamepad-exclusive = true
input.pointer_lock = true
"#;

    #[test]
    fn input_capabilities_parse_and_merge() {
        use super::super::{merge_capabilities, Capabilities, InputCaps};
        let m = crate::Manifest::from_str(GAME).unwrap();
        let i = m.capabilities.input.unwrap();
        assert_eq!((i.gamepad, i.gamepad_exclusive, i.pointer_lock, i.raw_hid), (Some(true), Some(true), Some(true), None));
        assert!(m.capabilities.extra.is_empty(), "input is not an unknown key: {:?}", m.capabilities.extra);
        let r = crate::validate(&m);
        assert!(r.errors.is_empty() && r.warnings.iter().all(|w| !w.contains("input")), "{r:?}");
        // A setup override drops one key and keeps the rest.
        let ovr = Capabilities { input: Some(InputCaps { pointer_lock: Some(false), ..Default::default() }), ..Default::default() };
        let mi = merge_capabilities(&m.capabilities, &ovr).input.unwrap();
        assert_eq!((mi.gamepad, mi.pointer_lock), (Some(true), Some(false)));
        // A misspelt input key is an error, not silently ignored.
        assert!(crate::Manifest::from_str(&GAME.replace("input.gamepad = true", "input.gamepd = true")).is_err());
        // Restricted and never-for-apps keys warn.
        let m = crate::Manifest::from_str(&GAME.replace("input.gamepad = true", "input.raw_hid = true\ninput.system_keys = true")).unwrap();
        let w = crate::validate(&m).warnings;
        assert!(w.iter().any(|w| w.contains("raw_hid")) && w.iter().any(|w| w.contains("system_keys")), "{w:?}");
    }
}

#[cfg(test)]
mod opens_tests {
    use super::*;

    #[test]
    fn background_lines_say_what_is_asked() {
        let m = Manifest::from_str(include_str!("../tests/accept/background.toml")).unwrap();
        assert_eq!(m.background_lines(), vec![
            "Opens when you sign in and keeps running in the background (if you allow it)".to_string(),
            "Lets devices on your network connect on port 8080 (if you allow it, per network)".to_string(),
        ]);
        let plain = Manifest::from_str(include_str!("../tests/accept/minimal.toml")).unwrap();
        assert!(plain.background_lines().is_empty());
    }

    #[test]
    fn opens_lines_and_lookup() {
        let m = Manifest::from_str(include_str!("../tests/accept/opens.toml")).unwrap();
        assert_eq!(m.opens("audio/flac"), Some(OpenMode::View));
        assert_eq!(m.opens("application/vnd.oasis.opendocument.text"), Some(OpenMode::Edit));
        assert_eq!(m.opens("application/pdf"), None);
        assert_eq!(m.opens_lines(), vec![
            "Open audio files: FLAC audio, MP3 audio".to_string(),
            "Open video files: MP4 video".to_string(),
            "Open and change document files: OpenDocument text".to_string(),
        ]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_pane_data_ok_rejects_traversal_and_reserved() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        for i in 0..len {
            kani::assume(buf[i] <= 0x7f);
        }
        // SAFETY: every byte in buf[..len] is <= 0x7f (valid ASCII UTF-8).
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        if pane_data_ok(s) {
            assert!(len >= 1);
            assert!(buf[0] != b'/' && buf[len - 1] != b'/');
            assert!(!s.starts_with("dev/") && s != "dev");
            assert!(!s.starts_with("atrium/") && s != "atrium");
            for i in 0..len {
                let c = buf[i];
                assert!(c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'/'));
            }
        }
        assert!(!pane_data_ok("dev/tty"));
        assert!(!pane_data_ok("atrium/sock"));
        assert!(!pane_data_ok("../etc"));
        assert!(!pane_data_ok("a/../b"));
        assert!(!pane_data_ok(""));
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_glob_match_total_and_reflexive() {
        let plen: usize = kani::any();
        let nlen: usize = kani::any();
        kani::assume(plen <= 4 && nlen <= 4);
        let pbuf: [u8; 4] = kani::any();
        let nbuf: [u8; 4] = kani::any();
        for i in 0..plen {
            kani::assume(pbuf[i] <= 0x7f);
        }
        for i in 0..nlen {
            kani::assume(nbuf[i] <= 0x7f);
        }
        // SAFETY: every byte in pbuf[..plen] and nbuf[..nlen] is <= 0x7f (valid ASCII UTF-8).
        let pat = unsafe { std::str::from_utf8_unchecked(&pbuf[..plen]) };
        // SAFETY: see above.
        let name = unsafe { std::str::from_utf8_unchecked(&nbuf[..nlen]) };
        let _ = glob_match(pat, name);

        let mut no_wild = true;
        for i in 0..nlen {
            if nbuf[i] == b'*' || nbuf[i] == b'?' {
                no_wild = false;
            }
        }
        if no_wild {
            assert!(glob_match(name, name));
        }
    }
}
