//! portcullis-ipc — wire protocol between `portcullis` CLI and
//! `portcullisd`. Newline-delimited JSON over a Unix-domain socket
//! at `SOCKET_PATH`. Each line is one `Request` from the client or
//! one `Response` from the daemon; framing is "until the next \n".
//!
//! JSON (vs bincode/protobuf) chosen so the protocol is debuggable
//! with `nc -U` and unimportant from a perf perspective — request
//! rate is "human-driven app launches", not anything hot.
//!
//! Versioning: every `Request` and `Response` is tagged with its
//! variant name via `#[serde(tag = "op")]` / `#[serde(tag = "kind")]`,
//! so adding new variants is forward-compatible (older daemons reply
//! `UnknownOp`; older clients ignore unknown response kinds).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io::{self, BufRead, Write};
use std::os::unix::net::UnixStream;

use serde::{Deserialize, Serialize};

use portcullis_toml::Capabilities;

pub mod calendar;
pub mod fdpass;
pub use fdpass::{recv_fds, send_fds, send_fds_with};

/// Default socket path. Created by portcullisd at startup mode 0666
/// (world-connectable); per-user authorization happens inside the
/// daemon via getpeereid(2). Lives under /atrium/sockets/, where
/// jails reach it through their socket mounts.
pub const SOCKET_PATH: &str = "/atrium/sockets/portcullis.sock";

/// The same socket under the per-service DIRECTORY convention:
/// `/atrium/sockets/<service>/<service>.sock`.
///
/// This exists because a jail cannot be given the flat path above.
/// `mount_nullfs` refuses to mount a unix-socket node ("must be either a file or
/// directory"), so every capability-granted socket is reached by mounting the
/// service's own directory — see portcullis-jail's `apply_socket`. With the
/// socket sitting loose in the shared sockets root there is no directory to
/// mount that wouldn't also expose every OTHER service's socket, which is
/// exactly the capability granularity that design protects.
///
/// portcullisd binds HERE and leaves the flat path as a symlink, so existing
/// clients (the CLI, anything holding `SOCKET_PATH`) keep working unchanged.
pub const SERVICE_SOCKET_PATH: &str = "/atrium/sockets/portcullis/portcullis.sock";

/// ★ The worker-call socket (app-composition.md §4): mounted into the jail
/// of an app that declares `[[workers]]` or `decoders`, and answering only
/// `Hello`, `WorkerCall` (its own workers) and `SystemWorker` (the system's
/// decoders it names, [`SYSTEM_WORKERS`]), so it gives an app nothing else
/// of portcullisd's.
pub const WORKERS_SOCKET_PATH: &str = "/atrium/sockets/workers/workers.sock";

/// Where a client should look for portcullisd: the per-service path first (the
/// only one that exists inside a jail), then the flat compat path.
///
/// Returning a path that exists — rather than one that merely might — keeps the
/// in-jail failure honest: if neither is present the caller reports "not
/// reachable" instead of a confusing ENOENT on a path that was never the right
/// one for its context.
pub fn resolve_socket_path() -> Option<&'static str> {
    [SERVICE_SOCKET_PATH, SOCKET_PATH]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
}

/// Protocol version — bumped if a wire-incompatible change lands.
/// Clients send their version in `Request::Hello`; mismatched versions
/// get `Response::ProtoMismatch` and the daemon closes the connection.
pub const PROTO_VERSION: u32 = 1;

/// The system's workers any app may call (`SystemWorker`;
/// app-composition.md C6, dev-tools.md §3.5): name, the installed bundle
/// that serves it. Each holds no capability and runs as its system worker
/// rule's uid, in a one-shot jail per call.
/// Limen roles with a pinned provider (contacts.md §14): started only
/// through `ExecRoleProvider`. Implementing one never makes an app a
/// provider limend may start through `ExecInstance` with its whole manifest.
pub const PINNED_ROLES: &[&str] = &["contact-picker", "contact-field"];

pub const SYSTEM_WORKERS: &[(&str, &str)] = &[("image", IMAGE_DECODE_APP), ("archive", ARCHIVE_DECODE_APP), ("contacts", CONTACTS_DECODE_APP)];

/// The image decoder (`SystemWorker { name: "image" }`): navigator-image's
/// decoders in a jail of their own.
pub const IMAGE_DECODE_APP: &str = "org.atrium.image-decode";

/// The archive decoder (`SystemWorker { name: "archive" }`, archive.md):
/// zip and tarballs listed and read in a jail of their own.
pub const ARCHIVE_DECODE_APP: &str = "org.atrium.archive-decode";

/// The vCard decoder (`SystemWorker { name: "contacts" }`, contacts.md
/// §12): address book files read in a jail of their own.
pub const CONTACTS_DECODE_APP: &str = "org.atrium.contacts-decode";

/// The bundle that serves the system worker `name`, if there is one.
pub fn system_worker_app(name: &str) -> Option<&'static str> {
    SYSTEM_WORKERS.iter().find(|(n, _)| *n == name).map(|(_, a)| *a)
}

/// The fetcher `OpenFetcher` starts (docs/spec/nuntius.md).
pub const NUNTIUS_APP: &str = "org.atrium.nuntius";

/// The reserved persona of the captive portal's sign-in window
/// (atrium-net.md §8.1 S3): portcullis-peer's `PORTAL_PERSONA`, for the
/// Navigator to know itself by.
pub const PORTAL_PERSONA: &str = "portal";

/// The reserved persona of a corporate VPN's sign-in window (vpn.md §9.3,
/// SAML): portcullis-peer's `VPN_PERSONA`, for the Navigator to know
/// itself by.
pub const VPN_PERSONA: &str = "vpn";

/// The content decryption module host `OpenCdm` starts (docs/spec/hospes.md).
pub const HOSPES_CDM_APP: &str = "org.atrium.hospes-cdm";

/// A live file handle plus its persistent backing filesystem identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkbookBookmark {
    pub volume: BookmarkVolume,
    pub length: u16,
    pub fid: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BookmarkVolume {
    Tessera([u8; 16]),
    Ufs([u8; 8]),
}

/// A broker-owned pending generation and its current display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWorkbook {
    pub id: [u8; 16],
    pub name: String,
    /// Transient chooser state. Omitted from ordinary choices and recovery markers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starting: bool,
}

/// The bounded reclaim signal a memory governor may request — mirrors jaild's
/// `ReapSignal` but keeps this app-protocol crate free of a jaild dependency
/// (portcullisd maps one to the other). No raw signal numbers cross the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GovSignal {
    /// SIGINFO — shed caches, keep running.
    Trim,
    /// SIGTERM — exit gracefully.
    Exit,
    /// SIGKILL — force.
    Kill,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Handshake; must be the first message on a fresh connection.
    Hello { version: u32 },
    /// Cheap liveness probe.
    Ping,
    /// A service that serves each jail through that jail's own door
    /// (`portcullis-doors`) asks for its doors. Only the service's own uid in
    /// its own jail is answered: with [`Response::Doors`], then one
    /// [`Response::Door`] for each jail that has one, each followed by its
    /// listening socket (SCM_RIGHTS), and from then on a `Door` when a jail
    /// starts and a [`Response::DoorRevoked`] before one is removed. The
    /// connection is the subscription; the service writes nothing more on it.
    Doors { service: String },
    /// On the connection that holds an `ExecInstance` (and only there,
    /// after `ReadyForFds`): how much memory that instance's jail uses now.
    /// Holding the connection is the authority, since only the launcher
    /// has it. Answered with [`Response::InstanceUsage`] echoing `seq`, at
    /// most one every [`INSTANCE_USAGE_GAP_MS`] (one asked sooner gets an
    /// `Error`); anything else written there gets an `Error` too.
    InstanceUsage { seq: u32 },
    /// "Can app `app_id` (with this manifest hash and these caps)
    /// launch right now?" Daemon returns `Authorized` if the policy
    /// already covers everything, `NeedsApproval` with the delta
    /// otherwise.
    Authorize {
        app_id:        String,
        manifest_hash: String,
        requested:     Capabilities,
    },
    /// "Persist a grant for these capabilities." Used by both the
    /// CLI bootstrap (`policy grant`) and, in the future, the
    /// prompt UI after the user clicks Allow.
    Grant {
        app_id:        String,
        manifest_hash: String,
        capabilities:  Capabilities,
    },
    /// Drop a previously persisted grant.
    Revoke { app_id: String },
    /// Re-read policy.toml from disk (for after manual edits).
    Reload,
    /// Run an installed app inside its per-app jail. Daemon does
    /// the policy check, the overlay mount, the jail(8) invocation,
    /// and the teardown — CLI just forwards and waits for the exit
    /// status. `bypass_policy = true` is the daemon-side equivalent
    /// of `portcullis launch --no-prompt` (dev mode; nothing
    /// persisted).
    ///
    /// Stdio: this commit (Phase 4.4 step 1) inherits the daemon's
    /// stdio, so app output lands in the daemon log. SCM_RIGHTS pty
    /// passing arrives in step 2 and replaces this with proper
    /// terminal handoff to the requesting client.
    Launch {
        app_id:        String,
        bypass_policy: bool,
        /// The persona to run the instance in (personas.md §3); absent =
        /// Personal. Each persona's instance is its own jail, uid and data.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persona:       Option<String>,
    },

    /// Run an installed app in a ONE-SHOT jail wired to the caller's stdio.
    ///
    /// ★★ A SEPARATE REQUEST, NOT A FLAG ON `Launch`, because it is a
    /// different lifecycle rather than a variant of the same one. `Launch` is
    /// an application: one jail per app id, a persistent overlay, a dedicated
    /// per-app uid, first-run setup, single-instance. This is a unit of work:
    /// a per-instance jail and root, a tmpfs upper layer discarded at exit,
    /// no overlay and no first-run, many concurrently from one app. Folding
    /// them together would put a boolean in the middle of the launch path
    /// deciding which half of it to skip.
    ///
    /// `instance` must be distinct across concurrent runs; the caller owns
    /// that. Signatures are REQUIRED on this path whatever the machine is
    /// configured for, because a worker pool launches continuously.
    ///
    /// Stdio handoff is identical to `Launch`: the daemon answers
    /// `ReadyForFds`, the client sends three descriptors over SCM_RIGHTS, and
    /// the jailed entry speaks on them directly.
    ExecInstance {
        app_id:   String,
        instance: Option<String>,
        tmpfs_mb: u32,
        /// Limits forwarded from `portcullis exec --daemon` (§6.5.2e). Absent
        /// on the wire from an older client = none asked.
        #[serde(default)]
        memory_mb: Option<u64>,
        #[serde(default)]
        cpu_pct: Option<u32>,
        #[serde(default)]
        require_memory_limit: bool,
        /// For a system caller under a `per_instance` worker rule (limend):
        /// the uid of the app instance this worker serves (the embed's
        /// parent), whose person and persona the worker's uid follows.
        /// Asked, the answer is `ReadyForFdsAs` with the worker's uid.
        #[serde(default)]
        serves: Option<u32>,
        /// With `serves`, for limend only: start the worker in this persona
        /// of the served instance's person ("personal" or a named one)
        /// rather than the instance's own, a share across personas
        /// (share-sheet.md §7). portcullisd starts it only while that
        /// person's `share` crossing switch from the instance's persona to
        /// this one is on.
        #[serde(default)]
        persona: Option<String>,
        /// With `serves`, for limend only, for a plugin (`editor-extension`,
        /// dev-tools.md §3.8): this workspace's `work`, read-only at `/work`
        /// in the plugin's jail. portcullisd mounts it only when the served
        /// instance's app picked that workspace and the plugin's installed
        /// manifest has `[roles.editor-extension] workspace-read = true`.
        #[serde(default)]
        workspace: Option<String>,
    },

    /// ★ limend only: `app_id`'s own settings pane (curia.md §15) for the
    /// settings app's instance `serves` (the embed's parent, whose uid
    /// limend has from its peer credentials), in `persona` of that
    /// instance's person ("personal" or a named one). portcullisd starts it
    /// only when `serves` is a launched app holding `app-grants`, the
    /// persona is the person's, and `app_id`'s installed manifest has
    /// `[roles.app-settings]`. It runs that entry as the app's own uid in
    /// the persona, in a one-shot jail with no capability of the app's and
    /// the app's data there at `/app-data`. The handoff is `ExecInstance`'s,
    /// answered `ReadyForFdsAs` with that uid; the jail goes when limend
    /// hangs up.
    ExecSettingsPane {
        app_id:   String,
        instance: Option<String>,
        serves:   u32,
        persona:  String,
    },

    /// ★ limend only: the provider of a pinned Limen role (contacts.md
    /// §14), `org.atrium.contacts` for `contact-picker` and
    /// `contact-field`, for the embed's parent `serves`. portcullisd starts
    /// it only when `serves` is a launched app, `app_id` is the pinned
    /// app for `role` and is installed by the pinned publisher. It runs the
    /// role's entry as `app_id`'s own uid in the **parent's** person and
    /// persona (never a persona limend names), with only what the role
    /// needs mounted. The handoff is `ExecInstance`'s, answered
    /// `ReadyForFdsAs`; the channel limend hands over is how limend knows
    /// the provider, and the jail goes when limend hangs up.
    ExecRoleProvider {
        app_id:   String,
        role:     String,
        instance: Option<String>,
        serves:   u32,
    },

    /// ★ One of the caller's own workers (app-composition.md §4.1,
    /// dev-tools-plan.md M5): `worker` names a `[[workers]]` entry of the
    /// caller's INSTALLED manifest, the caller being the launched app its
    /// peer uid resolves to, never anything it sends. The worker runs from
    /// the app's own signed bundle in a one-shot jail with no capability, as
    /// a uid of its own per (person, app, worker). `instance` keeps
    /// concurrent calls apart (portcullisd adds its own count). The handoff
    /// is `ExecInstance`'s: `ReadyForFds`, then three descriptors (the
    /// worker's stdin, stdout, stderr), then `LaunchExit` when it ends; the
    /// jail goes when the caller hangs up.
    WorkerCall {
        worker: String,
    },

    /// ★ One of the system's decoders ([`SYSTEM_WORKERS`]), for a launched
    /// app (never a worker) whose INSTALLED manifest names it in
    /// `decoders`: the system's installed bundle for `name`, in a
    /// one-shot jail with no capability, as its system worker rule's uid,
    /// never the caller's. The handoff is `WorkerCall`'s.
    SystemWorker {
        name: String,
    },

    /// ★ A fetcher of the caller's own: Nuntius (docs/spec/nuntius.md §2),
    /// the system's jailed fetcher, one instance per request. Requires the
    /// caller's INSTALLED manifest to hold `net-fetch`; the caller is
    /// identified by the launch registry (peer uid), never by anything it
    /// sends. The handoff is `ExecInstance`'s: `ReadyForFds`, then three
    /// descriptors (the channel's socket as stdin and stdout, and stderr),
    /// and the fetcher runs until the caller hangs up on this connection.
    /// The fetcher is always the system's installed one (`NUNTIUS_APP`), run
    /// as its own uid under the system worker rule, never as the caller.
    OpenFetcher,

    /// ★ A captive portal's sign-in window (atrium-net.md §8.1): a Nuntius
    /// like `OpenFetcher`'s, but one that asks the NETWORK's DNS servers
    /// (from atrium-net's `network-portal`) instead of the system's
    /// resolver, and may reach private addresses, where portals live.
    /// Requires the caller's INSTALLED manifest to hold `network-portal`
    /// (restricted to the Navigator). While it runs, atrium-net re-probes
    /// every 5 s; the handoff and lifetime are `OpenFetcher`'s.
    OpenPortalFetcher,

    /// ★ Open the sign-in window for the network the machine is on
    /// (atrium-net.md §8.1 S3/S4): the person's Navigator in its reserved
    /// `portal` persona ([`portcullis_peer`]'s `PORTAL_PERSONA`), started, or
    /// brought forward when `activation` (a press, purpose LINK) is given.
    /// From the bar, Curia or a notice, for the person the caller runs for.
    /// Answer: `Ok`.
    PortalWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation: Option<[u8; 16]>,
    },

    /// ★ The sign-in window's network (atrium-net.md §8.1 S3), from
    /// atrium-net through portcullisd. Only from the portal instance.
    /// Answer: `PortalStatus`.
    PortalStatus,

    /// ★ Open the sign-in window for VPN profile `profile` (vpn.md §9.3,
    /// SAML): the person's Navigator in its reserved `vpn` persona, at
    /// `start_url` (the gateway's single sign-on address), in that
    /// profile's own jar; it closes when it reaches `final_url`. Started,
    /// or brought forward when `activation` (a press, purpose LINK) is
    /// given. From Settings, for the person the caller runs for.
    /// Answer: `Ok`.
    VpnSignInWindow {
        profile: String,
        start_url: String,
        final_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation: Option<[u8; 16]>,
    },

    /// ★ The VPN sign-in window's profile and addresses. Only from that
    /// window's instance. Answer: `VpnSignInStatus`.
    VpnSignInStatus,

    /// ★ A content decryption module of the caller's own (docs/spec/hospes.md
    /// §3, §8.4): `hospes-cdm` (`HOSPES_CDM_APP`) in a one-shot jail of its
    /// own, as its own uid, never as the caller. Requires the caller's
    /// INSTALLED manifest to hold `protected-media`. portcullisd picks the
    /// library for `key_system` from the system's CDM install, and opens the
    /// store for (caller app, key system, `origin`); the caller names only
    /// the origin, and can reach no other app's stores. The handoff is
    /// `ExecInstance`'s: `ReadyForFds`, then three descriptors: the control
    /// channel's socket, the data channel's socket, and stderr. The CDM runs
    /// until the caller hangs up on this connection.
    OpenCdm {
        key_system: String,
        origin:     String,
    },

    /// "What may I launch?" — the installed-app catalog, for the launcher UI
    /// (Forum's dock). Requires the caller's manifest to hold `app-launch`.
    ///
    /// The daemon answers from its own view of the app tree rather than the
    /// caller reading the tree itself. That is the point: a jailed launcher
    /// never needs the app directory mounted, so it learns exactly what it may
    /// launch and nothing else about the filesystem — and the TCB stays the one
    /// deciding what is listed.
    Catalog,

    /// A memory governor (atrium-memoryd) asks portcullisd to signal a
    /// jaild-created jail's processes — the reclaim cascade. portcullisd checks
    /// the caller is a `memory_govern` service (its services.d manifest's
    /// exec.uid == the peer uid) and forwards to jaild as `Reap`; jaild applies
    /// its own jaild-created-only + `[resource_control]` gates. See
    /// `atrium-memory-pressure.md` §9.5.
    GovernReap {
        jail_name: String,
        signal:    GovSignal,
    },

    /// A memory governor (atrium-memfed) asks portcullisd to set a
    /// jaild-created jail's RCTL `memoryuse` cap (forwarded to jaild as
    /// `SetRctl`). Same `memory_govern` capability gate.
    GovernSetRctl {
        jail_name:    String,
        memoryuse_mb: u64,
    },

    /// The jailed, non-root session launcher (`_ostiarius`) asks portcullisd to
    /// launch a DECLARED session component (vestibulum, forum-wm, …). portcullisd
    /// checks the caller holds `session_launch` (its services.d manifest cap),
    /// looks `component_id` up in the session-component registry — an UNKNOWN id
    /// is refused, so `_ostiarius` can launch only the declared session set, never
    /// an arbitrary jail — fills the per-session owner, and forwards `CreateJail`
    /// to jaild. The procdesc is held by the TCB, not ostiarius. See
    /// docs/spec/ostiarius-privsep.md.
    LaunchSessionComponent {
        component_id: String,
        owner_name:   String,
        /// Whom it is shown to, for a component whose manifest says how it is
        /// told (`[exec] person_option`): the lock screen's locked person.
        /// Any other component is refused with one.
        #[serde(default)]
        for_person: Option<String>,
    },
    /// `_ostiarius` waits for a component it launched to end, so that it can
    /// launch it again. Answered `Ok` once `jail_name`'s process has ended or
    /// was torn down, at once if there is none or the name has gone to a later
    /// process than `pid`. Same `session_launch` gate; the connection serves
    /// nothing else meanwhile.
    AwaitSessionComponent { jail_name: String, pid: i32 },
    /// ★ After sign-in: start `owner`'s background apps that they allowed
    /// to open at sign-in (background-apps.md §3.3). Only from a
    /// `session_launch` service, as `LaunchSessionComponent`; portcullisd
    /// reads the list from the person's own grants, never from the request,
    /// and starts nothing already known this session. Answer: `Ok`.
    StartBackground { owner: String },
    /// ★ The bar's "Running in the background" list (background-apps.md
    /// §3.2): the background apps running for the caller's person, named
    /// from their installed manifests. Only from that person's own
    /// `org.atrium.forum-bar` session component. Answer: `BackgroundApps`.
    BackgroundApps,
    /// ★ Quit one of them: it is not started again this session. Same
    /// caller rule as `BackgroundApps`. Answer: `Ok`.
    BackgroundQuit {
        app_id:  String,
        #[serde(default)]
        persona: Option<String>,
    },
    /// ★ "Don't open at sign-in": turn the person's background switch off
    /// for that persona (no press: it only takes leave away). It keeps
    /// running until quit or the session ends, and is not restarted. Same
    /// caller rule. Answer: `Ok`.
    BackgroundOff {
        app_id:  String,
        #[serde(default)]
        persona: Option<String>,
    },

    /// What each running app of the caller's session uses (system-monitor.md
    /// §3.1). Only System Monitor (as the installer put it), forum-wm, a
    /// workspace and the person's own shell may ask; the last two see only
    /// their own persona, coarsely, at most once a second.
    Usage,
    /// The session person's encrypted folders by persona, for Backup
    /// (backup.md §13.11). Only horreumd (`_horreum`) may ask.
    BackupSources,
    /// A restored persona's folder root that takes its one restore
    /// (backup.md §15.10 step 3), by its name under the home
    /// (`Documents`): answered `RestoreTarget` and the folder's descriptor,
    /// cut to CAP_FSTAT. Only horreumd, for the session person.
    RestoreTarget {
        #[serde(default)]
        persona: Option<String>,
        name:    String,
    },
    /// A restored persona's restore is over, or "Start fresh" (§15.10
    /// step 5): no root of it takes a restore any more. Only horreumd, for
    /// the session person.
    RestoreFinished {
        #[serde(default)]
        persona: Option<String>,
    },
    /// End an instance [`Request::Usage`] listed (system-monitor.md §3.2):
    /// SIGTERM, or SIGKILL with `force`. From System Monitor, `activation`
    /// is its press (spent APPROVE); a workspace or the person's shell may
    /// quit only its own persona's apps that have no window, never force,
    /// at most four a minute.
    QuitApp {
        /// The instance id from `Usage`, 32 hex digits.
        instance: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        activation: Option<[u8; 16]>,
    },

    /// `_ostiarius` forwards a credential received from vestibulum for portcullisd
    /// to verify against PAM/shadow — which it can read as root; the hashes never
    /// leave portcullisd. Same `session_launch` gate. Returns only yes/no + the
    /// canonical username.
    VerifyCredential {
        user:     String,
        password: String,
    },

    /// `_ostiarius` asks portcullisd to tear down a session component it launched
    /// (logout, or the component exited). portcullisd closes the procdesc it holds
    /// for `jail_name` — killing the persist=0 jail — and RemoveJails it. A name
    /// that is no session component's is refused. Same `session_launch` gate.
    TeardownSessionComponent {
        jail_name: String,
    },

    /// `_ostiarius` tears down a session (`persona: None`) or quiesces one named
    /// persona (`persona: Some(p)`) before its Arca/Tessera keys are locked:
    /// portcullisd stops matching apps/consoles/background supervision and unmounts
    /// the corresponding app overlays while the keys are still open. Same
    /// `session_launch` gate. `Ok`, or an error naming what stayed in use.
    SessionEnded {
        user: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persona: Option<String>,
    },

    /// stoad (a `session_state` service) asks where `uid`'s sessions in
    /// `persona` are kept (stoa.md §5.4a): that persona's key group.
    /// Answer: `SessionStateDirReady`, then the open directory over
    /// SCM_RIGHTS; or `Error` saying why they are kept in memory only.
    SessionStateDir {
        uid: u32,
        persona: String,
    },

    /// A jailed system service declaring `persona_state_dir` in its
    /// `services.d` manifest (e.g. `atrium-gpu-broker` for compiled app shader
    /// caches) asks portcullisd for a service-owned leaf directory inside
    /// `uid`'s `persona` key group. The top-level dotdir name is fixed by the
    /// caller's manifest so a service can never name another service's subtree.
    /// Answer: `PersonaServiceDirReady`, then one open `dirfd` over SCM_RIGHTS;
    /// or `Error` saying why the service must keep that data in memory only.
    PersonaServiceDir {
        uid: u32,
        persona: String,
        leaf: String,
    },

    /// A jailed, non-root broker client (e.g. `_stoad`) asks portcullisd to
    /// exec a shell INSIDE an existing jaild-created jail on a pty — Stoa's
    /// jail-target sessions / `jexec` reimagined (stoa.md §4.5). portcullisd
    /// gates on the `jail_exec` capability (and `jail_exec_root` if
    /// `want_root`), forwards `ExecInJail` to jaild, and relays the two fds
    /// jaild returns — `[procdesc, pty_master]` — back to the caller over
    /// SCM_RIGHTS. The shell runs as the jail's own app-uid (non-root)
    /// unless `want_root`. Reply: `JailExecStarted` then the fds.
    ExecInJail {
        jail_name: String,
        path:      String,
        argv:      Vec<String>,
        #[serde(default)]
        want_root: bool,
        cols:      u16,
        rows:      u16,
    },

    /// ★ The apps that open `mime`, for the file manager's Open and Open
    /// with (docs/spec/opening-files.md §6.1). Only from the session's file
    /// manager (its INSTALLED manifest holds `removable-files`), as for
    /// dispensatord's CONNECT, or from an app holding `open-attachments`
    /// (Mail's Open with…, mail.md §8.2). Answer: `OpenApps`.
    OpenApps { mime: String },

    /// ★ Open a file in an app (opening-files.md §6.2). Only from the
    /// session's file manager, and only with `activation`, a press in its
    /// window that portcullisd spends with frescod (purpose OPEN), so a file
    /// is opened only because the user asked. `app` must declare `mime`
    /// (and `edit` it, for `write`); the app must be one the user's policy
    /// already lets run. Then `ReadyForFds`, one descriptor (the file,
    /// opened by the file manager with `O_NOFOLLOW`), and `Opened`. The app
    /// gets it narrowed, on its document channel. `always` makes `app` the
    /// user's default for `mime` (the Open with sheet's "Always").
    OpenFile {
        app:        String,
        mime:       String,
        /// The file's own name, for the app's title bar: never a path.
        name:       String,
        write:      bool,
        activation: [u8; 16],
        #[serde(default)]
        always:     bool,
        /// For a workbook selected in a Sheets embed. Limen supplied this UID
        /// to the file manager, and its persona determines the new jail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workbook_picker: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workbook_commit: Option<[u8; 16]>,
        /// Scrinium will send the save grant after the Open press is spent.
        #[serde(default)]
        prepare_workbook_commit: bool,
    },

    /// Start an empty workbook in a fresh Sheets jail on a Sheets press.
    NewWorkbook { activation: [u8; 16] },
    /// Restore a pending workbook in its own jail on a launcher press.
    RecoverWorkbook { activation: [u8; 16] },
    /// A fresh launcher press for a particular pending generation.
    RecoverSelectedWorkbook { activation: [u8; 16], id: [u8; 16] },
    /// Update only this document's display name after a confirmed Save As.
    NameWorkbookRecovery { id: [u8; 16], name: String },
    /// Scrinium supplies the current workbook and an already-held predecessor.
    /// With a generation, the reply carries one read-only historical file.
    WorkbookVersion { generation: Option<u64> },

    /// Issue or check a native bookmark against one held workbook descriptor.
    WorkbookBookmark { expected: Option<WorkbookBookmark> },

    /// Scrinium supplies a writable workbook and its staged replacement;
    /// the host gives the replacement the workbook's owner (the person).
    WorkbookOwner,

    /// File manager only (photos.md §13): whether app instance `uid`, the
    /// caller's person's and in `persona` (`personal` or a persona's name,
    /// the persona of the folder the file manager resolved), holds
    /// `capability` by the person's live grant (not the manifest alone).
    /// Answered with [`Response::Holds`]; anything it can't tell is `false`.
    AppHolds { uid: u32, persona: String, capability: String },

    /// Mail spends a fresh press to open a private invitation session in its persona.
    CalendarInvitation { activation: [u8; 16] },
    CalendarUpdate,

    /// ★ Open an attachment (mail.md §8.2). Only from an app whose
    /// installed manifest holds `open-attachments` (Mail), with
    /// `activation`, a press in its window spent here with frescod (purpose
    /// OPEN). Then `ReadyForFds` and one descriptor: a sealed (no write,
    /// grow or shrink), read-only memory file, never a path. portcullisd
    /// decides the type from its bytes and `name` itself, refuses programs,
    /// shortcuts and names that lie, and hands it read-only to the person's
    /// default app for the type, as `OpenFile` does; or to `app` (Open
    /// with…), which must open the type portcullisd decided. Answer:
    /// `Opened`.
    OpenAttachment {
        /// The attachment's own name: never a path.
        name:       String,
        activation: [u8; 16],
        #[serde(default)]
        app:        Option<String>,
    },

    /// ★ Hand a picture of the screen to an app (screenshot.md §3.2). Only
    /// from forum-wm (the `org.atrium.forum-wm` session component), after
    /// the person pressed Take or Print Screen. `instance`: the uid of the
    /// app instance that asked, which must run for the same person and
    /// whose installed manifest asks for `screen-capture`; `None` for the
    /// person's Screenshot app in `persona`, started if needed. Then `ReadyForFds` and
    /// one descriptor: a sealed memory file of exactly `height` rows of
    /// `width * 4` bytes, BGRA. It arrives on the app's document channel as
    /// `image/x-atrium-bgra; width=W; height=H`. Answer: `Opened`.
    DeliverPicture {
        #[serde(default)]
        instance: Option<u32>,
        /// The app it is for, and its persona (`None`: Personal); with an
        /// instance, what that uid must still be.
        app:      String,
        #[serde(default)]
        persona:  Option<String>,
        width:    u32,
        height:   u32,
    },

    /// ★ Save a download (personas.md §4.1, navigator-ui.md §6.4). Only
    /// from the Navigator (its installed manifest holds `navigator-broker`),
    /// after the person's press on Save, which it spent itself. Then
    /// `ReadyForFds` and one descriptor: a sealed memory file with the
    /// file's bytes. portcullisd writes it, under `name` or a new name
    /// beside it, into the Downloads of the caller's persona (the person's
    /// own for Personal, `~/.atrium/personas/<persona>/Downloads` for a
    /// named one), the person's with that folder's group, 0660, with
    /// `origin` recorded as `atrium.origin`. The Navigator never holds the
    /// person's folders. Answer: `Downloaded`.
    SaveDownload {
        /// The file's name: never a path.
        name:   String,
        /// Where it came from (at most 2048 bytes).
        origin: String,
    },

    /// ★ Open a download in an app (navigator-ui.md §6.4 "Open"). Only from
    /// the Navigator (`navigator-broker`), after the person's press on Open,
    /// which it spent itself. Then `ReadyForFds` and one sealed memory file,
    /// as `OpenAttachment`: portcullisd decides the type from the bytes and
    /// `name`, refuses programs and names that lie, and hands it read-only
    /// to the person's default app for the type, its instance in the
    /// Navigator's persona. Nothing is written to the person's folders.
    /// Answer: `Opened`.
    OpenDownload {
        /// The file's name: never a path.
        name: String,
    },

    /// ★ A link to open (opening-links.md §5), first step. Only from
    /// Monstrator (peer uid `_monstrator`). `asker_uid` is the app the
    /// person pressed in, `activation` that press, spent here with frescod
    /// (purpose LINK) for that uid, so Monstrator can't open links on its
    /// own. `scheme` is the link's; `app` names the app for an
    /// `atrium-app:` link. Answer: `LinkGranted`.
    LinkGrant {
        asker_uid:  u32,
        activation: [u8; 16],
        scheme:     String,
        #[serde(default)]
        app:        Option<String>,
    },
    /// ★ Second step: hand `url` to `app` under `grant` (once, within two
    /// minutes). `app` must be one `LinkGranted` listed; `url` must start
    /// with the grant's scheme. `always` makes it the person's default for
    /// the scheme (the sheet's "Always use"). Answer: `LinkDelivered`.
    DeliverLink {
        grant:  [u8; 16],
        app:    String,
        url:    String,
        #[serde(default)]
        always: bool,
        /// Open it in another persona (personas.md §6): one `LinkGranted`
        /// listed as allowed, by name (`personal` for Personal). `None`:
        /// the asker's own.
        #[serde(default)]
        persona: Option<String>,
    },

    /// ★ A console in an app's jail (docs/spec/homes.md §4): a shell as the
    /// app's uid for this person, on a new pty whose master side goes to the
    /// terminal app. Only from a launcher (its INSTALLED manifest holds
    /// `app-launch`), and only with `activation`, a press on Terminal in its
    /// window that portcullisd spends with frescod (purpose CONSOLE). Never
    /// for a system app (one the installer granted, or one asking for a
    /// system-only capability). Answer: `ConsoleOpened`.
    ///
    /// The terminal (`consoles`) asks for more of an app it shows a console
    /// of, with a key press in its window: `tab_of` a Stoa session of the
    /// person's for `app_id` (another shell in it), or `new_window`.
    Console {
        app_id:     String,
        activation: [u8; 16],
        #[serde(default)]
        tab_of:     Option<String>,
        #[serde(default)]
        new_window: bool,
    },

    /// ★ Settings' Apps page (curia.md §13): every installed app, what it
    /// asks for, and what the person has allowed. Only from an app whose
    /// INSTALLED manifest holds `app-grants`; about the person that app
    /// belongs to. Answer: `Access`.
    Access,
    /// ★ Take away what the person allowed `app_id` (their grant; the
    /// system's can't be). It asks again at its next launch. `app-grants`
    /// only. Answer: `Ok`.
    RemoveAccess { app_id: String },
    /// ★ Allow what `app_id`'s installed manifest asks for, as the person
    /// would at its first launch. `app-grants` only, and only with
    /// `activation`, a press on Allow in the asking app's window that
    /// portcullisd spends with frescod (purpose APPROVE). Never for an app
    /// asking for a restricted capability: only the system grants those.
    /// Answer: `Ok`.
    ApproveAccess { app_id: String, activation: [u8; 16] },
    /// ★ Let `app_id` run in the background in `persona` ("personal" or a
    /// persona's name), or stop letting it (background-apps.md §3.2).
    /// `app-grants` only. Turning on needs `activation`, a press portcullisd
    /// spends with frescod (purpose APPROVE), and an app the person has
    /// already allowed to run; turning off needs no press. Answer: `Ok`.
    SetBackground {
        app_id:     String,
        persona:    String,
        on:         bool,
        #[serde(default)]
        activation: Option<[u8; 16]>,
    },
    /// ★ Let `app_id`'s `listen` ports through for `persona`, or stop
    /// (background-apps.md §4.2). `network` false: the grant itself (this
    /// computer; off takes it all away). `network` true: the network the
    /// computer is on now, for `local-network` ports; an open Wi-Fi network
    /// is refused. `app-grants` only; on needs the APPROVE press, off none.
    /// Answer: `Ok`.
    SetListen {
        app_id:     String,
        persona:    String,
        #[serde(default)]
        network:    bool,
        on:         bool,
        #[serde(default)]
        activation: Option<[u8; 16]>,
    },
    /// ★ A connected socket to the caller's person's own server on
    /// `port` (background-apps.md §4.4): a `this-computer` listen port of
    /// one of that person's apps in the caller's persona, running now and
    /// allowed. Only an app holding `navigator-broker` may ask; the person
    /// and persona come from the caller's uid. Answer: `LocalPort`, then
    /// the socket (one descriptor), or `Error`.
    OpenLocalPort { port: u16 },
    /// ★ Settings' Links section (opening-links.md §4.4): each link scheme
    /// an installed app takes, those apps, and the person's default.
    /// `app-grants` only, about the person that app belongs to. Answer:
    /// `Links`.
    Links,
    /// ★ Make `app` the person's default for `scheme` links (it must take
    /// them), or with `None` ask each time. `app-grants` only, and only
    /// with `activation`, a press in the asking app's window that
    /// portcullisd spends with frescod (purpose APPROVE). Answer: `Ok`.
    SetLinkDefault {
        scheme:     String,
        #[serde(default)]
        app:        Option<String>,
        activation: [u8; 16],
    },
    /// ★ Settings' Share section (share-sheet.md §4.4): every share-target
    /// installed for the person, in the order the share sheet lists them,
    /// and which it doesn't. `app-grants` only, about the person that app
    /// belongs to. Answer: `ShareTargets`.
    ShareTargets,
    /// ★ The share sheet's order (`order`, first first) and the apps it
    /// doesn't list (`hidden`); apps that aren't installed share-targets
    /// for the person are dropped. `app-grants` only, and only with
    /// `activation`, a press portcullisd spends with frescod (purpose
    /// APPROVE). Answer: `Ok`.
    SetShareTargets {
        order:      Vec<String>,
        hidden:     Vec<String>,
        activation: [u8; 16],
    },
    /// ★ Settings' Personas section (personas.md §6): the person's named
    /// personas and which crossing switches are on. `app-grants` sees all switches,
    /// a `home-files` manager sees file switches. Both answer only
    /// about the person that app belongs to. Answer: `Crossings`.
    Crossings,
    /// ★ Turn one crossing switch on or off: `from` may send `kind`
    /// (`links`, `files`, `clipboard`) to `to`, personas by name
    /// (`personal` for Personal). `app-grants` only, with `activation`, a
    /// press in the asking app's window that portcullisd spends with
    /// frescod (purpose APPROVE); turning one on then needs the person's
    /// verification on Sigillum's sheet (`VERIFY_USER`), so a moment at an
    /// unlocked machine can't open a path. Answer: `Ok`.
    SetCrossing {
        from:       String,
        to:         String,
        kind:       String,
        on:         bool,
        activation: [u8; 16],
    },

    /// A new window of the caller's own app in another of the person's
    /// personas (`personal` for Personal): its instance there started, or
    /// brought forward if it runs (navigator-ui.md §2.4, the New window
    /// menu). Nothing crosses: the instance starts as it would from the
    /// dock. With `activation`, a press in the caller's window that
    /// portcullisd spends with frescod (purpose LINK). Answer: `Ok`.
    NewWindowIn {
        persona:    String,
        activation: [u8; 16],
    },

    /// The person's workspaces (homes.md §5), Scratch made at the first
    /// ask. Asked by a launcher or by the person (not an app). Answer:
    /// `WorkspaceList`. A workspace's terminal is a `Console` whose
    /// `app_id` is `workspace/<name>`.
    Workspaces,
    /// Settings only. Credential metadata for a workspace of the caller's owner.
    WorkspaceCredentials { workspace: String, persona: String },
    /// Settings only. Spend a press, then grant or revoke a stored credential.
    SetWorkspaceCredential {
        workspace: String,
        persona: String,
        credential: [u8; 16],
        granted: bool,
        activation: [u8; 16],
    },
    /// Make a workspace. `network`: "outbound" (the default), "registries"
    /// or "none".
    WorkspaceNew {
        name:      String,
        toolchain: String,
        #[serde(default)]
        network:   Option<String>,
        #[serde(default)]
        uses:      Vec<String>,
    },
    /// Its settings: what it uses (read-only links, §5.2) and its network.
    /// Takes effect at its next start; a running one is stopped.
    WorkspaceSet {
        name:    String,
        #[serde(default)]
        network: Option<String>,
        #[serde(default)]
        uses:    Option<Vec<String>>,
        /// Share compiled objects with linked workspaces (§5.4, W9).
        #[serde(default)]
        object_cache: Option<bool>,
        /// The hosts a `registries` workspace reaches (dev-tools.md §5.2);
        /// an empty list is the default registries.
        #[serde(default)]
        hosts: Option<Vec<String>>,
        /// Its `screenshot` command may ask Forum for pictures
        /// (screenshot.md §6). Off unless the person turns it on.
        #[serde(default)]
        screenshots: Option<bool>,
    },
    /// Stop its jail (its consoles end); its files stay.
    WorkspaceStop { name: String },
    /// Delete it and everything in its `work`. Only with `activation`, a
    /// press on Delete in the asking app's window that portcullisd spends
    /// with frescod (purpose APPROVE). Refused while another workspace
    /// uses it.
    WorkspaceDelete { name: String, activation: [u8; 16] },
    /// A copy of `name` as `new_name` (homes.md §5.4): its settings, its
    /// `work` and its root, build output and all, under its own uid.
    WorkspaceDuplicate { name: String, new_name: String },
    /// Run what the workspace built (homes.md §5.3, W5): `project` is a
    /// folder in its `work` (empty: `work` itself) holding `atrium.toml`
    /// and the entry it names. Installed as the dev app
    /// `dev.<person>.<name>.<id>`, granted what it declares, and started.
    /// From an app, only with `activation`, a press on Run (purpose
    /// LAUNCH); the person's own CLI needs none. Answer: `WorkspaceRan`.
    WorkspaceRun { name: String, #[serde(default)] project: String, #[serde(default)] activation: [u8; 16] },
    /// Run under the debugger (dev-tools.md §7.2, dev-tools-plan.md M10):
    /// as `WorkspaceRun`, but the dev app starts under `lldb-server` in its
    /// own jail once a debugger connects to `address` (on the workspace's
    /// own loopback, from inside it: `gdb-remote <address>`). Only dev
    /// builds: installed apps are never debuggable (D9). Answer:
    /// `WorkspaceDebugging`.
    WorkspaceDebug { name: String, #[serde(default)] project: String, #[serde(default)] activation: [u8; 16] },
    /// Run with the inspector (dev-tools.md §3.6, D23–D25): as
    /// `WorkspaceRun`, and the answer `WorkspaceRan` is followed by one
    /// descriptor, a stream socket whose other end the dev app finds at fd 3
    /// (`ATRIUM_INSPECT_FD=3`). A Pergola dev build answers the inspector's
    /// questions on it (`pergola::inspect`); anything else ignores it. Only
    /// dev builds, only to the app that pressed Run.
    WorkspaceInspect { name: String, #[serde(default)] project: String, #[serde(default)] activation: [u8; 16] },
    /// Move the cores the workspace's dev builds left in their own overlays
    /// into its `work/.atrium/cores/` (dev-tools.md §7.2), as
    /// `<app id>.<core name>`. Answer: `WorkspaceCores`, the copies' paths
    /// relative to `work`.
    WorkspaceCores { name: String },
    /// An IDE (`workspace-exec`, homes.md §5.3, W6) is given workspace
    /// `name`: only with `activation`, a press in the IDE's window that
    /// portcullisd spends with frescod (purpose APPROVE). Its `work` is then
    /// at `/work/<name>` in the IDE's jail, now and at each launch, and the
    /// IDE may `WorkspaceExec` there. Answer: `Ok`.
    WorkspacePick { name: String, activation: [u8; 16] },
    /// Run `argv` in picked workspace `name`'s jail as its uid, in
    /// `work/<cwd>` (`cwd` relative, no `..`). Answer: `WorkspaceExecStarted`,
    /// then over SCM_RIGHTS `[procdesc, stdin, output]`: the process
    /// descriptor (closing it ends the command; it reports POLLHUP when the
    /// command is done), the command's standard input, and its standard
    /// output and error together. Read the answer with
    /// [`read_response_unbuffered`] so the descriptors aren't lost.
    WorkspaceExec { name: String, argv: Vec<String>, #[serde(default)] cwd: String },
    /// Run `pkg` as root inside workspace `name`'s jail (dev-tools.md §6.1,
    /// dev-tools-plan.md M2): `argv` is `["pkg", <subcommand>, ...]` with an
    /// allowed subcommand (install, delete, upgrade, info, search,
    /// autoremove, clean). From an app (the Terminal, the Workspaces app, an
    /// IDE given the workspace) only with `activation`, a press in its
    /// window on what `argv` shows (purpose APPROVE); the person's own CLI
    /// needs none. Answered as [`Request::WorkspaceExec`]:
    /// `WorkspaceExecStarted`, then `[procdesc, stdin, output]`.
    WorkspaceAdmin { name: String, argv: Vec<String>, #[serde(default)] activation: [u8; 16] },
    /// Ask system service `service` (one of
    /// `portcullis_policy::workspace_ask::SERVICES`) op `service_op` with `body` for
    /// workspace `name` (passwords.md §12.1), after a press in the caller's
    /// window on what the Terminal showed (purpose APPROVE). portcullisd adds
    /// the person, the workspace's persona and the workspace; the service
    /// decides what a workspace may do. Answer: `WorkspaceAsked`.
    WorkspaceAsk { name: String, service: String, service_op: u16, body: Vec<u8>, #[serde(default)] activation: [u8; 16] },

    /// The caller's own persona (personas.md §3), read from the launch
    /// registry by its PEER UID, never from anything it sends: an app
    /// that runs once per persona (the Navigator) names its windows by
    /// it. Answer: `Persona`.
    Persona,

    /// ★ The launch question (personas.md §3): the person's personas,
    /// Personal first, and for `app_id` the one last used and whether it
    /// spans personas (then nothing is asked). From a launcher (its
    /// INSTALLED manifest holds `app-launch`), Settings (`app-grants`), or
    /// the person's own CLI; about the person the caller runs for.
    /// Answer: `PersonaList`.
    PersonaList {
        #[serde(default)]
        app_id: Option<String>,
    },

    /// ★ Settings' Personas page (personas.md §2): add persona `name` in
    /// `colour` (one of the persona colours no other persona has).
    /// `app-grants` only, about the person that app runs for, with
    /// `activation`, a press portcullisd spends with frescod (APPROVE).
    /// Answer: `Ok`.
    AddPersona { name: String, colour: String, activation: [u8; 16] },
    /// ★ Give persona `name` another colour. As `AddPersona`.
    SetPersonaColour { name: String, colour: String, activation: [u8; 16] },
    /// ★ Remove persona `name` (personas.md §4.1): refused while any of its
    /// apps runs; then, after a press (APPROVE) and the person's
    /// verification on Sigillum's sheet (`VERIFY_USER`), its apps' data
    /// (`~/.atrium/persona-apps/<name>/<id>`) is deleted, its crossing switches go
    /// and it leaves the policy file. `app-grants` only. Answer: `Ok`.
    RemovePersona { name: String, activation: [u8; 16] },
    /// ★ Settings' VPN page (vpn.md §9.7): which of the person's personas
    /// route through which tunnel, by cryptad's profile name. `app-grants`
    /// only. Answer: `PersonaVpns`.
    PersonaVpns,
    /// ★ Persona `name`'s apps go through tunnel `vpn` (None: direct). As
    /// `SetPersonaColour`, and refused while any of its apps runs: an
    /// instance's routing table is fixed when it starts.
    SetPersonaVpn { name: String, vpn: Option<String>, activation: [u8; 16] },
    /// Read-only `(owner, persona, app_id, jail_name, jail_gen, worker_jails[])`
    /// snapshot for authorized system observers (`instance_snapshot` / `memory_govern` / root).
    InstanceSnapshot,
    /// Transient Game Mode RCTL lease forwarded to `jaild` (`ttl_ms` + EOF revert).
    GovernGameModeRctl {
        jail_name: String,
        jail_gen: u64,
        ttl_ms: u64,
        #[serde(default)]
        memoryuse_mb: Option<u64>,
        #[serde(default)]
        pcpu: Option<u32>,
        #[serde(default)]
        readbps: Option<u64>,
        #[serde(default)]
        writebps: Option<u64>,
        #[serde(default)]
        readiops: Option<u64>,
        #[serde(default)]
        writeiops: Option<u64>,
    },
    /// Clear a transient Game Mode RCTL lease on `(jail_name, jail_gen)`.
    GovernClearGameModeRctl {
        jail_name: String,
        jail_gen: u64,
    },
    /// Transient `dummynet(4)` network shaping lease forwarded to `jaild`.
    GovernGameModeNetQos {
        jail_name: String,
        jail_gen: u64,
        tier: NetQosTier,
        #[serde(default)]
        bw_kbps: Option<u32>,
        ttl_ms: u64,
    },
    /// Clear a transient `dummynet(4)` lease on `(jail_name, jail_gen)`.
    GovernClearGameModeNetQos {
        jail_name: String,
        jail_gen: u64,
    },
}

/// Network QoS shaping tier for [`Request::GovernGameModeNetQos`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetQosTier {
    Priority,
    BulkCap,
}

/// Immutable `(jail_name, jail_gen)` reference to a worker or build jail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerJailRef {
    pub jail_name: String,
    pub jail_gen: u64,
}

/// Read-only live instance entry returned by [`Response::InstanceSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceSnapshotEntry {
    pub uid: u32,
    pub owner: String,
    pub app_id: String,
    #[serde(default)]
    pub persona: Option<String>,
    pub jail_name: String,
    #[serde(default)]
    pub jid: i32,
    pub jail_gen: u64,
    #[serde(default)]
    pub worker_jails: Vec<WorkerJailRef>,
    /// True when the app's manifest declares an interactive-realtime workload
    /// (`category = "game"` or `[performance].profile = "interactive-realtime"`).
    #[serde(default)]
    pub interactive_realtime: bool,
}

/// Read-only live system-service jail entry returned by
/// [`Response::InstanceSnapshot`] (`docs/spec/gpu-brokerd.md` §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSnapshotEntry {
    pub jail_name: String,
    pub jid: i32,
    pub jail_gen: u64,
    pub uid: u32,
}

/// A persona in the launch question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaOption {
    /// By name; `personal` for Personal.
    pub name: String,
    /// One of the persona colours (Personal: none).
    #[serde(default)]
    pub colour: Option<String>,
}

/// Who allowed what an app has now (curia.md §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessBy {
    /// The person, at a launch or from Settings.
    You,
    /// The system policy (the installer): not the person's to change.
    System,
}

/// One installed app on Settings' Apps page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessEntry {
    pub id:   String,
    pub name: String,
    /// Who allowed it to run as it is; `None` when it would ask first.
    pub by:   Option<AccessBy>,
    /// Everything it asks for, one line each (the launch prompt's words).
    pub asks: Vec<String>,
    /// What it asks for and hasn't been allowed (empty when it runs
    /// unasked). Starts "Manifest has changed …" after an update.
    pub missing: Vec<String>,
    /// The person has a grant for it (Remove takes it away), and when.
    pub yours: Option<String>,
    /// The restricted capabilities it asks for: only the system grants
    /// these, so Settings can't approve it.
    pub restricted: Vec<String>,
    /// It has a settings pane of its own (`[roles.app-settings]`), which
    /// Settings shows inside its window (curia.md §15).
    #[serde(default)]
    pub settings: bool,
    /// It asks to run in the background (`[background.resident]`,
    /// background-apps.md §3.2), and where the person lets it.
    #[serde(default)]
    pub background: Option<BackgroundAccess>,
    /// Its `listen` ports, when it asks for any.
    #[serde(default)]
    pub listen: Option<ListenAccess>,
}

/// One running app instance, for System Monitor and `portcullis apps`.
/// One persona's encrypted folders (backup.md §13.11): the volume and key
/// group they are in, whether its key is loaded, and each folder's quota
/// domain with its path under the person's home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupPersona {
    /// `None`: Personal.
    pub persona: Option<String>,
    /// 32 hex digits.
    pub volume_uuid: String,
    pub group: u64,
    pub open: bool,
    pub folders: Vec<BackupFolder>,
    /// Restored from a backup disk, and the restore isn't over (§15.10).
    #[serde(default)]
    pub restore_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFolder {
    pub domain: u64,
    /// The folder's path under the home, as `Documents` or `.atrium/apps`.
    pub name: String,
    /// An empty root waiting for its one restore.
    #[serde(default)]
    pub restore_root: bool,
}

/// A counter the system can't give is `None`, never 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppUsage {
    /// Random, 32 hex digits: names this instance, never a later one.
    pub instance: String,
    pub app_id: String,
    /// From the installed manifest, never from the app.
    pub name: String,
    /// `None`: Personal.
    pub persona: Option<String>,
    /// Seconds it has run.
    pub running_secs: Option<u64>,
    pub cpu_ns: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub swap_bytes: Option<u64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub net_rx: Option<u64>,
    pub net_tx: Option<u64>,
    /// Its manifest asks for a display: it may have a window.
    pub windowed: bool,
}

/// One row of the bar's "Running in the background" list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundApp {
    pub app_id:  String,
    /// From the installed manifest, never from the app.
    pub name:    String,
    /// `None`: Personal.
    pub persona: Option<String>,
    /// It crashed too often and restarts are paused for a while.
    #[serde(default)]
    pub paused:  bool,
    /// The person's switch to open it at sign-in is on.
    #[serde(default)]
    pub at_sign_in: bool,
    /// Connections reaching its `listen` ports now, when it has any open.
    #[serde(default)]
    pub connections: Option<u32>,
    /// Its local-network ports are allowed, but not on this network.
    #[serde(default)]
    pub not_on_this_network: bool,
}

/// An app's background switch on Settings' Apps page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundAccess {
    /// It opens at sign-in (`start = "sign-in"`); otherwise only once opened.
    pub at_sign_in: bool,
    /// The personas it may run in the background in now ("personal" or a
    /// persona's name). Empty after an update until the person allows it
    /// again.
    pub allowed_in: Vec<String>,
    /// The person had allowed it for an older manifest.
    #[serde(default)]
    pub stale: bool,
}


/// An app's `listen` ports on Settings' Apps page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenAccess {
    pub ports: Vec<ListenPort>,
    /// The persona whose instance gets them, while allowed.
    #[serde(default)]
    pub persona: Option<String>,
    /// The networks `local-network` ports hold on.
    #[serde(default)]
    pub networks: Vec<String>,
    /// The person had allowed it for an older manifest.
    #[serde(default)]
    pub stale: bool,
    /// The network the computer is on now, as a grant names it.
    #[serde(default)]
    pub here: Option<String>,
    /// Why the network now can't be allowed (open Wi-Fi, none).
    #[serde(default)]
    pub here_why: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenPort {
    pub port: u16,
    #[serde(default)]
    pub udp: bool,
    /// `from = "local-network"`; otherwise this computer.
    pub local_network: bool,
}

/// A credential the person can grant to the selected workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCredential {
    pub id: [u8; 16],
    pub kind: WorkspaceCredentialKind,
    pub label: String,
    pub granted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCredentialKind {
    SshKey,
    HttpsToken,
}

/// A workspace, for Forum and Scrinium.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub name:      String,
    pub toolchain: String,
    /// "personal" until personas exist (personas.md, a proposal).
    pub persona:   String,
    pub network:   String,
    pub uses:      Vec<String>,
    pub running:   bool,
    /// Shares compiled objects with linked workspaces (§5.4, W9).
    #[serde(default)]
    pub object_cache: bool,
    /// The hosts a `registries` workspace's proxy admits (dev-tools.md
    /// §5.2): its own list, or the default registries when `hosts_default`.
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub hosts_default: bool,
    /// Its `screenshot` command may ask Forum for pictures.
    #[serde(default)]
    pub screenshots: bool,
}

/// A toolchain New workspace offers; `available` false until its layer
/// can be installed (atrium-devjail.md §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Toolchain {
    pub id:        String,
    pub name:      String,
    pub available: bool,
}

/// A share-target in Settings' Share section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareTargetRow {
    pub id:     String,
    pub name:   String,
    /// The share sheet doesn't list it.
    pub hidden: bool,
}

/// An app that opens a type, for the Open with sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkChoice {
    pub id:      String,
    pub name:    String,
    /// The person's default for the scheme (or the system's, unchosen).
    pub default: bool,
}

/// A persona a link may open in, on Monstrator's sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaChoice {
    /// By name; `personal` for Personal.
    pub name: String,
    /// One of the persona colours (Personal: none).
    #[serde(default)]
    pub colour: Option<String>,
    /// The asking app's own persona.
    pub here: bool,
    /// Whether the person's switch lets the link cross into it.
    pub allowed: bool,
    /// Apps taking the link that only this persona may get: the asker's
    /// own app in another persona (the Work Navigator's link opening in
    /// the Personal one).
    #[serde(default)]
    pub also: Vec<LinkChoice>,
}

/// One crossing switch that is on: `from` may send `kind` to `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossingSwitch {
    pub from: String,
    pub to:   String,
    pub kind: String,
}

/// The kinds a crossing switch names in Settings (personas.md §6).
pub const CROSSING_KINDS: &[&str] = &["links", "clipboard", "files", "share", "printers"];

/// A link scheme in Settings' Links section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkScheme {
    pub scheme: String,
    /// The apps that take it, by name; `default` marks the one that opens
    /// it now (none: Monstrator asks).
    pub apps:   Vec<LinkChoice>,
    /// The default is the person's choice, not the system's.
    pub yours:  bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenChoice {
    pub id:      String,
    pub name:    String,
    /// It edits the type (`mode = "edit"`).
    pub edit:    bool,
    /// The user's default for the type (or the system's, unchosen).
    pub default: bool,
}

/// One installed app, as the daemon is willing to describe it to a launcher.
///
/// Deliberately just what a launcher must draw and act on — id, name, blurb,
/// icon. No entry path, no bundle hash, no capability set: the launcher only
/// ever names an app back to the daemon, so nothing here needs to describe how
/// it would run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id:          String,
    pub name:        String,
    pub description: Option<String>,
    pub icon:        Option<String>,
    /// The uid this app runs as for the asking person (the launch registry's
    /// binding), `None` until it first ran. Surfaces carry their owner's uid,
    /// so this is how a launcher tells which apps have windows up (forum.md
    /// §6.1) without reading the registry, which a jailed launcher cannot.
    #[serde(default)]
    pub uid:         Option<u32>,
    /// The app's own icon when `icon` is a path in its bundle: the SVG's text
    /// (at most `portcullis_toml::icon::MAX_ICON_BYTES`), read by the daemon
    /// because a jailed launcher cannot see the bundle. The launcher parses it
    /// under a strict profile; `None` → the system icon set or a letter tile.
    #[serde(default)]
    pub icon_svg:    Option<String>,
    /// The app may have a console (homes.md §4, decision H5): a launcher
    /// shows Terminal for it.
    #[serde(default)]
    pub console:     bool,
    /// Its instances in the person's named personas (personas.md §7: the
    /// dock gives each its own tile with a persona badge), by uid like
    /// `uid`. Personal's is `uid`.
    #[serde(default)]
    pub instances:   Vec<CatalogInstance>,
}

/// An app's instance in a named persona, for a launcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogInstance {
    pub persona: String,
    pub uid:     u32,
    /// Its colour's name (`fresco_protocol::persona::COLOURS`), `None`
    /// when unknown: drawn grey.
    #[serde(default)]
    pub colour:  Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// Handshake reply; daemon advertises its proto version.
    Hello { version: u32 },
    Pong,
    /// [`Request::Doors`] accepted: a new set begins, and `count` doors
    /// follow at once. Doors the service held from an earlier connection
    /// are not in it unless sent again.
    Doors { count: u32 },
    /// One jail's door: the listening socket follows as one descriptor.
    /// Whoever connects through it is in jail `jid` (named `jail`) and runs
    /// as `uid`.
    Door {
        jid: i32,
        uid: u32,
        jail: String,
        #[serde(default)]
        jail_gen: u64,
        #[serde(default)]
        owner_uid: u32,
        #[serde(default)]
        gpu_preference: Option<String>,
    },
    /// The jail is going: close its door and end what was served through it.
    DoorRevoked { jid: i32 },
    /// [`Request::InstanceUsage`]: the jail's resident memory and its
    /// smallest memory cap, in bytes; `None` where racct can't say.
    InstanceUsage { seq: u32, memory: Option<u64>, memory_cap: Option<u64> },
    /// Authorize → all requested caps already granted.
    Authorized,
    /// Authorize → needs user approval. `delta` is human-readable
    /// reason lines (suitable for a prompt UI or CLI message).
    NeedsApproval { delta: Vec<String> },
    /// Grant or Revoke → success.
    Ok,
    /// Generic error reply with a message.
    Error { message: String },
    /// Wire-version mismatch; client should disconnect.
    ProtoMismatch { server_version: u32 },
    /// Daemon doesn't recognize this op (forward-compat).
    UnknownOp,
    /// Launch → app exited with this status.
    /// `code = None` if the jail terminated by signal (Unix
    /// convention: signal-exit doesn't have a numeric exit code).
    LaunchExit { code: Option<i32> },
    /// Launch → setup or teardown failed before/after the app ran.
    LaunchFailed { stage: String, message: String },
    /// Launch handshake: daemon has read+parsed the Launch request,
    /// passed the policy gate, and is now blocked in `recv_fds`
    /// waiting for the client's stdio. The CLI replies by sending
    /// the SCM_RIGHTS sendmsg with the three fds. This round-trip
    /// drains the daemon's BufReader so the cmsg's 1-byte payload
    /// can't be silently swallowed by a buffered read.
    ReadyForFds,
    /// The Open press was spent. Send the 16 raw grant bytes, then the
    /// same workbook's descriptor via SCM_RIGHTS on this connection.
    ReadyForWorkbookCommit,
    /// The selected execution account, before the caller hands over any fds.
    /// Returned for Limen providers and settings panes, and other instances
    /// that requested a served identity. Execution is pinned to this UID.
    ReadyForFdsAs { uid: u32 },
    /// Catalog → the apps this caller may launch.
    CatalogList { apps: Vec<CatalogEntry> },

    /// Launch → the app is `instances = "single"` and one is already running.
    ///
    /// Refusing is correct; reporting it as a failure is not. Without this, a
    /// duplicate launch surfaced as a raw jail(8) "already exists" line plus a
    /// generic non-zero exit, which a launcher cannot tell apart from a broken
    /// app — so clicking a dock icon twice showed an error instead of raising
    /// the window that was already there.
    ///
    /// `uid` is the running instance's per-app uid. That is what makes this
    /// actionable: surfaces carry `owner_uid`, so a launcher can find the live
    /// window and focus it without needing the launch registry (which a jailed
    /// launcher cannot read).
    AlreadyRunning { app_id: String, jid: i32, uid: u32 },

    /// OpenApps → the apps that open the type, the default first.
    OpenApps { apps: Vec<OpenChoice> },
    /// LinkGrant → a grant for one link, for `person`, and the apps that
    /// take the scheme there (the asker left out), the default first.
    LinkGranted {
        grant: [u8; 16], person: String, apps: Vec<LinkChoice>,
        /// The person's personas, the asker's first, each with whether the
        /// link may cross into it (personas.md §6). Empty: no named persona.
        #[serde(default)]
        personas: Vec<PersonaChoice>,
        /// An `atrium-app:` link to an app that isn't installed: the one
        /// app listed is to be installed first, through the install sheet
        /// (opening-links.md §4.3, L5), then delivered as any other.
        #[serde(default)]
        install: bool,
    },
    /// DeliverLink → handed to `app` (its name).
    LinkDelivered { app: String },
    /// Links → each scheme an app takes, by scheme.
    Links { schemes: Vec<LinkScheme> },
    /// ShareTargets → each share-target, in the share sheet's order.
    ShareTargets { targets: Vec<ShareTargetRow> },
    /// Crossings → the person's named personas (by name, with colour) and
    /// the switches that are on.
    Crossings { personas: Vec<(String, String)>, on: Vec<CrossingSwitch> },
    /// OpenFile → handed to `app` (started for it, or already running).
    Opened { app: String, name: String },
    /// [`Request::AppHolds`].
    Holds { held: bool },
    /// Retained generation for the supplied workbook revision, if available.
    WorkbookVersion { generation: Option<u64> },
    WorkbookBookmark { bookmark: Option<WorkbookBookmark> },
    /// WorkbookOwner → the replacement now belongs to the workbook's owner.
    WorkbookOwned,
    PendingWorkbooks { books: Vec<PendingWorkbook> },
    /// OpenLocalPort → the app serving the port (its id and name) and the
    /// address the socket that follows is connected to (`ip:port`), which
    /// the asker checks against the socket's peer.
    LocalPort { app_id: String, app_name: String, addr: String },
    /// A download saved: the name it has, and its folder in words
    /// ("Downloads", "Work's Downloads").
    Downloaded { name: String, place: String },
    /// PortalStatus → the network's name (the Wi-Fi network's, else the
    /// interface's), where its sign-in starts (`None`: atrium-net knows no
    /// router), and whether it is online now (the window closes then).
    PortalStatus { network: String, start_url: Option<String>, online: bool },
    /// VpnSignInStatus → the profile the window signs in to, where its
    /// sign-in starts, the address that ends it, and its live Crypta attempt.
    VpnSignInStatus { profile: String, start_url: String, final_url: String, attempt: String },
    /// Console → the shell runs; its terminal window is `title`.
    ConsoleOpened { title: String },
    /// A Run started: the dev app's id and what it was granted.
    WorkspaceRan { app_id: String, capabilities: Vec<String> },
    /// A Run under the debugger: the dev app starts when a debugger in the
    /// workspace connects to `address` (`127.0.0.1:<port>`). `program` is
    /// the path the app runs from, which the workspace sees too: the
    /// debugger's target (`lldb <program> -o 'gdb-remote <address>'`).
    WorkspaceDebugging { app_id: String, capabilities: Vec<String>, address: String, #[serde(default)] program: String },
    /// The cores copied, relative to the workspace's `work`.
    WorkspaceCores { files: Vec<String> },
    /// A `WorkspaceExec` started (pid in the workspace's jail); three
    /// descriptors follow.
    WorkspaceExecStarted { pid: i32 },
    /// The service's answer to a `WorkspaceAsk`: its status and body.
    WorkspaceAsked { status: u8, body: Vec<u8> },
    /// Access → each installed app, by name.
    Access { apps: Vec<AccessEntry> },

    /// Answer to `BackgroundApps`.
    BackgroundApps { apps: Vec<BackgroundApp> },

    /// Answer to `Usage`. `truncated`: more than 256 were running.
    Usage { apps: Vec<AppUsage>, truncated: bool },

    /// Answer to `BackupSources`: the person, their login uid, and each
    /// persona's group.
    BackupSources { person: String, login_uid: u32, personas: Vec<BackupPersona> },
    /// Answer to `RestoreTarget`: the folder's quota domain; its
    /// descriptor follows (one, over SCM_RIGHTS).
    RestoreTarget { domain: u64 },
    /// Answer to `RestoreFinished`: how many roots stopped waiting.
    RestoreFinished { cleared: u32 },

    /// Answer to `Workspaces` (and to `WorkspaceNew`/`WorkspaceSet`: the
    /// list after the change).
    WorkspaceCredentials { credentials: Vec<WorkspaceCredential> },
    WorkspaceList { workspaces: Vec<WorkspaceInfo>, toolchains: Vec<Toolchain> },

    /// Launch → policy gate refused. `delta` is the human-readable
    /// list of capabilities the user hasn't granted yet (suitable
    /// for showing in a prompt UI). Distinct from LaunchFailed —
    /// this is "needs interactive approval", not a permanent error.
    /// The CLI may prompt the user and re-issue Launch with
    /// bypass_policy=true (Allow Once) or call Grant first then
    /// re-issue (Allow Always).
    LaunchNeedsApproval { delta: Vec<String> },

    /// LaunchSessionComponent → the session jail was created. The procdesc is
    /// held by the TCB; ostiarius gets the identifiers for status/teardown.
    SessionComponentLaunched { pid: i32, jid: i32, jail_name: String },
    /// VerifyCredential → the credential is valid; the canonical username.
    CredentialVerified { user: String },

    /// ExecInJail → the shell is running inside the jail on a pty. Two fds
    /// follow over SCM_RIGHTS, in order: `[procdesc, pty_master]`. `uid` is
    /// the uid the shell actually runs as inside the jail (the jail's
    /// app-uid, or 0 if `want_root` was granted) — for the caller's logs.
    JailExecStarted { pid: i32, uid: u32 },
    /// The session-state directory follows (one descriptor).
    SessionStateDirReady,
    /// The persona key-group service directory follows (one descriptor).
    PersonaServiceDirReady,

    /// Persona → the caller's: `None` for Personal, else the named
    /// persona and its colour (one of portcullis-policy's
    /// `PERSONA_COLOURS`).
    /// `others`: the person's other personas by name (`personal` for
    /// Personal), for a New window menu; empty with no named persona.
    Persona {
        name:   Option<String>,
        colour: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        others: Vec<String>,
    },

    /// PersonaList → Personal first, then the named personas (just
    /// Personal: nothing to ask). `last`: the one `app_id` last ran in, by
    /// name. `spans`: `app_id` runs once for every persona, so a launch
    /// names none.
    PersonaList {
        personas: Vec<PersonaOption>,
        #[serde(default)]
        last:     Option<String>,
        #[serde(default)]
        spans:    bool,
    },
    /// PersonaVpns → (persona, tunnel) for each persona that uses one.
    PersonaVpns { routes: Vec<(String, String)> },
    /// Answer to [`Request::InstanceSnapshot`].
    InstanceSnapshot {
        instances: Vec<InstanceSnapshotEntry>,
        #[serde(default)]
        build_jails: Vec<WorkerJailRef>,
        #[serde(default)]
        services: Vec<ServiceSnapshotEntry>,
    },
}

/// `OpenAttachment` from an app whose installed manifest holds
/// `open-attachments` (mail.md §8.2, archive.md §15): hand `fd`, a sealed
/// memory file, to portcullisd at `socket` with the press that asked. It
/// decides the type from the name and bytes and opens it in the person's
/// default app, or in `app` (Open with…). That app's name, or why not.
pub fn open_attachment(socket: &std::path::Path, name: &str, activation: [u8; 16], fd: std::os::fd::RawFd, app: Option<&str>) -> Result<String, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("Atrium's app launcher isn't reachable ({e})"))?;
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { .. }) => {}
        Ok(r) => return Err(format!("the app launcher answered {r:?}")),
        Err(e) => return Err(format!("the app launcher: {e}")),
    }
    match round_trip(&mut s, &Request::OpenAttachment { name: name.into(), activation, app: app.map(String::from) }).map_err(|e| e.to_string())? {
        Response::ReadyForFds => {}
        Response::Error { message } => return Err(message),
        r => return Err(format!("an odd answer: {r:?}")),
    }
    send_fds(&s, &[fd]).map_err(|e| e.to_string())?;
    match read_response(&mut s).map_err(|e| e.to_string())? {
        Response::Opened { app, .. } => Ok(app),
        Response::Error { message } => Err(message),
        r => Err(format!("an odd answer: {r:?}")),
    }
}

/// Send one request and read one response over a connected stream.
/// Convenience for synchronous client code.
pub fn round_trip(stream: &mut UnixStream, req: &Request) -> io::Result<Response> {
    write_request(stream, req)?;
    read_response(stream)
}

pub fn write_request<W: Write>(w: &mut W, req: &Request) -> io::Result<()> {
    let mut line = serde_json::to_vec(req).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

pub fn write_response<W: Write>(w: &mut W, resp: &Response) -> io::Result<()> {
    let mut line = serde_json::to_vec(resp).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// The least time between two [`Request::InstanceUsage`] answers on one
/// connection: each is a jaild round trip and two rctl runs.
pub const INSTANCE_USAGE_GAP_MS: u64 = 1000;

/// The longest [`Request::InstanceUsage`] line portcullisd reads on an
/// instance's connection; longer is answered with an `Error` and dropped.
pub const MAX_USAGE_LINE: usize = 128;

/// The longest request line portcullisd reads. No request carries bulk
/// data; the largest (argv lists, workspace layouts) are a few KiB.
pub const MAX_REQUEST_LINE: usize = 1 << 20;

/// The longest response line a client reads from portcullisd.
pub const MAX_RESPONSE_LINE: usize = MAX_REQUEST_LINE;

/// Maximum wire identifier token length (`app_id`, `jail_name`, `persona`, `worker`).
pub const MAX_TOKEN_LEN: usize = 128;

fn has_dotdot_bytes(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'.' && bytes[i + 1] == b'.' {
            return true;
        }
        i += 1;
    }
    false
}

/// Validate a bounded ASCII wire token (`[A-Za-z0-9._-]`, non-empty, no `..`, not `.`).
pub fn valid_wire_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_TOKEN_LEN
        && s != "."
        && s != ".."
        && !has_dotdot_bytes(s.as_bytes())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validate a `WorkerJailRef` (`jail_name` valid token and `jail_gen != 0`).
pub fn valid_jail_ref(r: &WorkerJailRef) -> bool {
    valid_wire_token(&r.jail_name) && r.jail_gen != 0
}

/// Validate a single newline-terminated wire frame slice within `max_bytes`.
pub fn valid_line_frame(bytes: &[u8], max_bytes: usize) -> bool {
    !bytes.is_empty()
        && bytes.len() <= max_bytes
        && bytes.last() == Some(&b'\n')
        && !bytes[..bytes.len() - 1].contains(&b'\n')
}

/// Validate a wire line read length and newline termination against `max_bytes`.
pub fn check_wire_line_bounds(
    n: usize,
    ends_with_nl: bool,
    max_bytes: usize,
) -> Result<(), &'static str> {
    if n == 0 {
        return Err("eof");
    }
    if !ends_with_nl {
        return Err(if n > max_bytes {
            "frame too long"
        } else {
            "frame cut off by close"
        });
    }
    if n > max_bytes {
        return Err("frame too long");
    }
    Ok(())
}

/// Read one request line. The daemon reads from any local uid, jailed apps
/// included, so the line is bounded: past [`MAX_REQUEST_LINE`] without a
/// newline is an error, not more memory.
pub fn read_request<R: BufRead>(r: &mut R) -> io::Result<Request> {
    let mut line = Vec::new();
    let n = r.take(MAX_REQUEST_LINE as u64 + 1).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "client closed"));
    }
    if let Err(why) = check_wire_line_bounds(n, line.last() == Some(&b'\n'), MAX_REQUEST_LINE) {
        let msg = if why == "frame too long" {
            "request frame too long"
        } else {
            "request frame cut off by close"
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    serde_json::from_slice(line.trim_ascii_end())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData,
                 format!("bad request frame: {e}")))
}

/// [`read_response`] without read-ahead: one byte at a time up to the
/// newline, so data (and descriptors) sent after the answer stay on the
/// socket for [`recv_fds`].
pub fn read_response_unbuffered<R: Read>(r: &mut R) -> io::Result<Response> {
    read_response_bounded(r, 1 << 20)
}

/// [`read_response_unbuffered`] for a reader that expects only short
/// answers: a line past `max` bytes is an error.
pub fn read_response_bounded<R: Read>(r: &mut R, max: usize) -> io::Result<Response> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match r.read(&mut b) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed")),
            Ok(_) => {}
            // A signal that arrived during the read took nothing off the stream.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "response frame too long"));
        }
    }
    serde_json::from_slice(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad response frame: {e}")))
}

pub fn read_response<R: Read>(r: &mut R) -> io::Result<Response> {
    let br = io::BufReader::new(r);
    let mut line = Vec::new();
    let max_u64 = u64::try_from(MAX_RESPONSE_LINE).unwrap_or(1 << 20);
    let n = br.take(max_u64.saturating_add(1)).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"));
    }
    if let Err(why) = check_wire_line_bounds(n, line.last() == Some(&b'\n'), MAX_RESPONSE_LINE) {
        let msg = if why == "frame too long" {
            "response frame too long"
        } else {
            "response frame cut off by close"
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    serde_json::from_slice(line.trim_ascii_end())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData,
                 format!("bad response frame: {e}")))
}

use std::io::Read;

// ── tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use portcullis_toml::NetworkCap;

    #[test]
    fn an_interrupted_read_does_not_end_an_unbuffered_answer() {
        /// Gives its bytes one at a time, each after an interrupted read.
        struct Halting(Vec<u8>, bool);
        impl Read for Halting {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.1 = !self.1;
                if self.1 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if self.0.is_empty() {
                    return Ok(0);
                }
                out[0] = self.0.remove(0);
                Ok(1)
            }
        }
        let mut line = serde_json::to_vec(&Response::ReadyForFds).unwrap();
        line.push(b'\n');
        let got = read_response_bounded(&mut Halting(line, false), 512).unwrap();
        assert!(matches!(got, Response::ReadyForFds), "{got:?}");
    }

    #[test]
    fn pending_workbook_starting_is_optional_on_the_wire() {
        let ordinary = serde_json::json!({"id": vec![0u8; 16], "name": "Proof.csv"});
        let mut book: PendingWorkbook = serde_json::from_value(ordinary.clone()).unwrap();
        assert!(!book.starting);
        assert_eq!(serde_json::to_value(&book).unwrap(), ordinary);
        book.starting = true;
        let mut frame = Vec::new();
        write_response(&mut frame, &Response::PendingWorkbooks { books: vec![book.clone()] }).unwrap();
        match read_response(&mut frame.as_slice()).unwrap() {
            Response::PendingWorkbooks { books } => assert_eq!(books, vec![book]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exec_instance_limits_are_optional_on_the_wire() {
        // An older CLI sends no limits; it must still parse, as "none asked".
        let r: Request = serde_json::from_str(
            r#"{"op":"exec_instance","app_id":"a","instance":null,"tmpfs_mb":64}"#).unwrap();
        match r {
            Request::ExecInstance { memory_mb, cpu_pct, require_memory_limit, .. } =>
                assert_eq!((memory_mb, cpu_pct, require_memory_limit), (None, None, false)),
            other => panic!("{other:?}"),
        }
        let s = serde_json::to_string(&Request::ExecInstance { app_id: "a".into(), instance: None, tmpfs_mb: 64,
            memory_mb: Some(512), cpu_pct: Some(100), require_memory_limit: true, serves: None, persona: None, workspace: None }).unwrap();
        assert!(s.contains("\"memory_mb\":512") && s.contains("\"cpu_pct\":100") && s.contains("\"require_memory_limit\":true"), "{s}");
    }

    #[test]
    fn roundtrip_authorize_request() {
        let mut caps = Capabilities::default();
        caps.clipboard = Some(true);
        caps.network   = Some(portcullis_toml::NetworkSpec::Mode(NetworkCap::Loopback));
        let req = Request::Authorize {
            app_id:        "org.atrium.edit".into(),
            manifest_hash: "sha256:abc".into(),
            requested:     caps,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains("\"op\":\"authorize\""));
        let back: Request = serde_json::from_str(&s).unwrap();
        match back {
            Request::Authorize { app_id, .. } => assert_eq!(app_id, "org.atrium.edit"),
            _ => panic!("wrong variant"),
        }
    }

    /// Lock the governor-broker wire format (portcullisd + the daemons depend on
    /// it): the `op` tags and the bounded GovSignal round-trip.
    #[test]
    fn roundtrip_govern_requests() {
        let r = Request::GovernReap {
            jail_name: "app-org-atrium-web".into(),
            signal: GovSignal::Exit,
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains("\"op\":\"govern_reap\""));
        assert!(s.contains("\"signal\":\"exit\""));
        match serde_json::from_str::<Request>(&s).unwrap() {
            Request::GovernReap { jail_name, signal } => {
                assert_eq!(jail_name, "app-org-atrium-web");
                assert_eq!(signal, GovSignal::Exit);
            }
            _ => panic!("wrong variant"),
        }

        let r = Request::GovernSetRctl {
            jail_name: "app-org-atrium-web".into(),
            memoryuse_mb: 2048,
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains("\"op\":\"govern_set_rctl\""));
        match serde_json::from_str::<Request>(&s).unwrap() {
            Request::GovernSetRctl { memoryuse_mb, .. } => assert_eq!(memoryuse_mb, 2048),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn roundtrip_needs_approval_response() {
        let r = Response::NeedsApproval {
            delta: vec!["Use the fresco graphics service".into()],
        };
        let s = serde_json::to_string(&r).unwrap();
        let back: Response = serde_json::from_str(&s).unwrap();
        match back {
            Response::NeedsApproval { delta } => assert_eq!(delta.len(), 1),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn newline_framing_via_pipe() {
        use std::io::Cursor;
        let req1 = Request::Ping;
        let req2 = Request::Reload;
        let mut buf = Vec::new();
        write_request(&mut buf, &req1).unwrap();
        write_request(&mut buf, &req2).unwrap();
        let mut br = io::BufReader::new(Cursor::new(buf));
        let r1 = read_request(&mut br).unwrap();
        let r2 = read_request(&mut br).unwrap();
        assert!(matches!(r1, Request::Ping));
        assert!(matches!(r2, Request::Reload));
    }

    #[test]
    fn response_lines_are_bounded_and_require_newline() {
        let ok = format!("{}\n", serde_json::to_string(&Response::Pong).unwrap());
        assert!(matches!(read_response(&mut ok.as_bytes()).unwrap(), Response::Pong));

        let endless = vec![b' '; MAX_RESPONSE_LINE + 4096];
        let e = read_response(&mut &endless[..]).unwrap_err();
        assert!(e.to_string().contains("too long"), "{e}");

        let cut = &ok.as_bytes()[..ok.len() - 1];
        let mut cut_slice = cut;
        let e_cut = read_response(&mut cut_slice).unwrap_err();
        assert!(e_cut.to_string().contains("cut off"), "{e_cut}");

        assert_eq!(
            read_response(&mut &b""[..]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    /// Review 2026-11-24 (H2): a client that never sends a newline used to
    /// grow the root broker's buffer without bound.
    #[test]
    fn request_lines_are_bounded() {
        let ok = format!("{}\n", serde_json::to_string(&Request::Hello { version: 1 }).unwrap());
        assert!(matches!(read_request(&mut ok.as_bytes()).unwrap(), Request::Hello { version: 1 }));
        let endless = vec![b' '; MAX_REQUEST_LINE + 4096];
        let mut r = io::BufReader::new(&endless[..]);
        let e = read_request(&mut r).unwrap_err();
        assert!(e.to_string().contains("too long"), "{e}");
        let cut = &ok.as_bytes()[..ok.len() - 1];
        assert!(read_request(&mut &cut[..]).unwrap_err().to_string().contains("cut off"));
        assert_eq!(read_request(&mut &b""[..]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn gamemode_snapshot_and_lease_requests_roundtrip() {
        let reqs = [
            Request::InstanceSnapshot,
            Request::GovernGameModeRctl {
                jail_name: "build-fabrica-1".into(),
                jail_gen: 7,
                ttl_ms: 8_000,
                memoryuse_mb: None,
                pcpu: Some(25),
                readbps: Some(10_000_000),
                writebps: Some(5_000_000),
                readiops: None,
                writeiops: Some(200),
            },
            Request::GovernClearGameModeRctl {
                jail_name: "build-fabrica-1".into(),
                jail_gen: 7,
            },
            Request::GovernGameModeNetQos {
                jail_name: "app-game--0".into(),
                jail_gen: 12,
                tier: NetQosTier::Priority,
                bw_kbps: None,
                ttl_ms: 5_000,
            },
            Request::GovernClearGameModeNetQos {
                jail_name: "app-game--0".into(),
                jail_gen: 12,
            },
        ];
        for r in reqs {
            let mut buf = Vec::new();
            write_request(&mut buf, &r).unwrap();
            let mut br = io::BufReader::new(std::io::Cursor::new(buf));
            let decoded = read_request(&mut br).unwrap();
            assert_eq!(
                serde_json::to_string(&decoded).unwrap(),
                serde_json::to_string(&r).unwrap()
            );
        }

        let resp = Response::InstanceSnapshot {
            instances: vec![InstanceSnapshotEntry {
                uid: 41001,
                owner: "ada".into(),
                app_id: "org.example.game".into(),
                persona: Some("work".into()),
                jail_name: "app-org-example-game--0".into(),
                jid: 42,
                jail_gen: 12,
                worker_jails: vec![WorkerJailRef {
                    jail_name: "w-helper-41001-1".into(),
                    jail_gen: 13,
                }],
                interactive_realtime: true,
            }],
            build_jails: vec![WorkerJailRef {
                jail_name: "build-fabrica-1".into(),
                jail_gen: 7,
            }],
            services: vec![ServiceSnapshotEntry {
                jail_name: "atrium-frescod".into(),
                jid: 5,
                jail_gen: 2,
                uid: 65010,
            }],
        };
        let encoded = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&encoded).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), encoded);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_wire_token_bounds() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in `raw[..len]` are assumed ASCII (`< 0x80`).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if valid_wire_token(s) {
            assert!(!s.is_empty() && s.len() <= MAX_TOKEN_LEN);
            assert!(s != "." && s != ".." && !has_dotdot_bytes(s.as_bytes()));
        }
        assert!(!valid_wire_token(""));
        assert!(!valid_wire_token("."));
        assert!(!valid_wire_token(".."));
        assert!(!valid_wire_token("a/b"));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_jail_ref_bounds() {
        let gen: u64 = kani::any();
        let good_name: bool = kani::any();
        let jr = WorkerJailRef {
            jail_name: if good_name { "j1".into() } else { "..".into() },
            jail_gen: gen,
        };
        assert_eq!(valid_jail_ref(&jr), good_name && gen != 0);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_line_frame_bounds() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        let max_bytes: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if valid_line_frame(slice, max_bytes) {
            assert!(!slice.is_empty());
            assert!(slice.len() <= max_bytes);
            assert_eq!(slice.last(), Some(&b'\n'));
            assert!(!slice[..slice.len() - 1].contains(&b'\n'));
        }

        let n: usize = kani::any();
        let ends_nl: bool = kani::any();
        let res = check_wire_line_bounds(n, ends_nl, max_bytes);
        assert_eq!(res.is_ok(), n > 0 && ends_nl && n <= max_bytes);
    }
}

/// The jail the peer connected to `stream` runs in (0: the host), from its
/// pid (`LOCAL_PEERCRED`) and `kern.proc.pid`. None when either read fails,
/// so a caller that needs the host denies. cr_pid is the process that
/// connected: if it passed the socket on and exited, and a host process got
/// its pid, this reads jid 0 (hard to time; kern.randompid makes it harder).
#[cfg(target_os = "freebsd")]
pub fn peer_jid(stream: &UnixStream) -> Option<i32> {
    // SAFETY: xucred is plain data; zeroed is a valid value to be overwritten.
    let mut xu: libc::xucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::xucred>() as libc::socklen_t;
    // SAFETY: `xu` and `len` are valid out-pointers sized for LOCAL_PEERCRED.
    let r = unsafe { libc::getsockopt(std::os::fd::AsRawFd::as_raw_fd(stream), 0, libc::LOCAL_PEERCRED, (&mut xu as *mut libc::xucred).cast(), &mut len) };
    if r != 0 || xu.cr_version != libc::XUCRED_VERSION {
        return None;
    }
    // SAFETY: with XUCRED_VERSION the kernel fills cr_pid in the union.
    let pid = unsafe { xu.cr_pid__c_anonymous_union.cr_pid };
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: kinfo_proc is plain data; zeroed is a valid value to be overwritten.
    let mut k: libc::kinfo_proc = unsafe { std::mem::zeroed() };
    let mut klen = std::mem::size_of::<libc::kinfo_proc>();
    // SAFETY: `k` has room for one entry of `klen` bytes; the kernel writes at most that.
    let r = unsafe { libc::sysctl(mib.as_ptr(), 4, (&mut k as *mut libc::kinfo_proc).cast(), &mut klen, std::ptr::null(), 0) };
    (r == 0 && klen == std::mem::size_of::<libc::kinfo_proc>() && k.ki_pid == pid).then_some(k.ki_jid)
}

#[cfg(not(target_os = "freebsd"))]
pub fn peer_jid(_stream: &UnixStream) -> Option<i32> {
    None
}
