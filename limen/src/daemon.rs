//! limend (limen.md §1, §4, §5, §7).
//!
//! One thread per connection. Each connection has an outbox, drained by its
//! own thread between requests, so events never interleave with a reply.
//! frescod and portcullisd sit behind [`Compositor`] and [`Launcher`], so
//! the whole broker runs in tests with fakes.
//!
//! Identity is the connection: a parent's uid comes from the socket, and
//! its app id from the launch registry. A spawned child's connection is
//! one limend made and handed to portcullisd, so limend knows which embed
//! it is. A system provider is recognised by its registry app id.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aqueduct::{flag, Connection};
use serde::Serialize;

use crate::catalogue::{self, Provider, SlotKind};
use crate::proto::{self, op, refusal, ChildEvent, EmbedId, ParentEvent, Reply, WindowToken};

/// frescod's slot op (fresco_protocol::slot, on the activation socket).
pub trait Compositor: Send {
    /// Bind `child` into `parent` at `rect` (parent surface px), or release
    /// it with `None`. A bind answers the two windows' owner uids.
    fn bind(&mut self, parent: WindowToken, child: WindowToken, kind: SlotKind, rect: Option<[f32; 4]>, z: u8)
        -> Result<(u32, u32), u8>;

    /// A new embed-only frescod connection whose windows belong to
    /// `owner_uid` (fresco-video.md §8 S1): every window it opens stays
    /// hidden until bound, so a child can't put a top-level window on screen.
    fn embed_connection(&mut self, owner_uid: u32) -> Result<UnixStream, u8>;

    /// One compositor-owned control for the currently bound island.
    fn watch_island_stop(&mut self, _parent: WindowToken, _child: WindowToken) -> io::Result<Option<UnixStream>> {
        Ok(None)
    }

    /// Whether frescod routed a pointer or key press to `window` in the
    /// last `ms` (the PiP gesture check). No frescod support: never.
    fn pressed_within(&mut self, _window: WindowToken, _ms: u32) -> bool {
        false
    }

    /// As [`Self::pressed_within`], spending the press: the next ask is
    /// no until another press. No frescod support: never.
    fn spend_press(&mut self, _window: WindowToken, _ms: u32) -> bool {
        false
    }

    /// Spend the activation `token` that `presenter_uid`'s window minted,
    /// for `purpose` (frescod's `CONSUME`): a real press, once. No frescod
    /// support: never.
    fn spend_token(&mut self, _token: [u8; 16], _presenter_uid: u32, _purpose: u8) -> bool {
        false
    }

    /// Take `child` out of `parent`'s slot but keep it shown, for Forum to
    /// place in the `pip` layer. A later `bind` puts it back.
    fn release(&mut self, _parent: WindowToken, _child: WindowToken) -> Result<(), u8> {
        Err(u8::MAX)
    }
}

/// portcullisd's embed-mode `ExecInstance` (limen.md §4).
pub trait Launcher: Send {
    /// Start `app_id` for `embed` with `channel` as its limend connection.
    /// Returns the uid the child runs as.
    fn launch(&mut self, app_id: &str, embed: EmbedId, channel: UnixStream) -> Result<u32, String>;
    /// [`Launcher::launch`] for the parent running as `parent_uid`: a
    /// launcher whose children run as a uid of the parent's instance
    /// (person and persona) needs it.
    fn launch_for(&mut self, app_id: &str, embed: EmbedId, channel: UnixStream, parent_uid: u32) -> Result<u32, String> {
        let _ = parent_uid;
        self.launch(app_id, embed, channel)
    }
    /// [`Launcher::launch_for`], with the child in `persona` (one of the
    /// parent's person's) rather than the parent's own: a share across
    /// personas (share-sheet.md §7). The launcher's authority decides
    /// whether that crossing is on; one that can't ask refuses.
    fn launch_in(&mut self, app_id: &str, embed: EmbedId, channel: UnixStream, parent_uid: u32, persona: &str) -> Result<u32, String> {
        let _ = (app_id, embed, channel, parent_uid);
        Err(format!("this launcher starts nothing in another persona ({persona})"))
    }
    /// `app_id`'s own settings pane (curia.md §15) for Settings running as
    /// `parent_uid`, in `persona` of its person: the app's settings entry,
    /// as the app's own uid in that persona, with its data and nothing else
    /// of its manifest's. The launcher's authority decides whether the
    /// parent may; one that can't ask refuses.
    fn launch_settings(&mut self, app_id: &str, embed: EmbedId, channel: UnixStream, parent_uid: u32, persona: &str) -> Result<u32, String> {
        let _ = (app_id, embed, channel, parent_uid);
        Err(format!("this launcher starts no settings panes ({persona})"))
    }
    /// Start the fixed Ludus scene worker for the parent running as
    /// `parent_uid`, with `wire`, its end of the private scene channel, as
    /// its standard output. A launcher that starts none refuses.
    fn launch_scene(&mut self, embed: EmbedId, channel: UnixStream, parent_uid: u32, wire: UnixStream) -> Result<u32, String> {
        let _ = (embed, channel, parent_uid, wire);
        Err("this launcher starts no scene workers".into())
    }
    /// Start the fixed Navigator engine with its private fetch transport.
    /// `memory_mb`: a tighter memory limit than the engine manifest's (a
    /// part of a page, [`crate::web_island::PART_MEMORY_MB`]); `None` for a
    /// whole page, which gets the manifest's.
    fn launch_island(&mut self, _embed: EmbedId, _channel: UnixStream, _parent_uid: u32, _fetch: UnixStream, _memory_mb: Option<u64>) -> Result<u32, String> {
        Err("this launcher does not support an island fetch channel".into())
    }
    /// Start the engine as a standby for `parent_uid`'s next island
    /// (navigator-islands.md D7): the same jail, uid and limits as
    /// [`Launcher::launch_island`] for a part of a page (its memory limit is
    /// [`crate::web_island::PART_MEMORY_MB`]), but with no fetch socket yet. The engine
    /// warms up and then waits on `channel` for the fetch socket, which
    /// limend sends when an island is asked for. Without one (the default),
    /// every island starts cold.
    fn launch_island_standby(&mut self, _embed: EmbedId, _channel: UnixStream, _parent_uid: u32) -> Result<u32, String> {
        Err("this launcher keeps no standby engines".into())
    }
    /// A plugin (`editor-extension`) for the parent running as
    /// `parent_uid`, held to [`catalogue::PLUGIN_MEMORY_MB`] and
    /// [`catalogue::PLUGIN_CPU_PCT`].
    /// With `workspace`, that workspace's `work` read-only at `/work`.
    fn launch_plugin(&mut self, app_id: &str, embed: EmbedId, channel: UnixStream, parent_uid: u32, workspace: Option<&str>) -> Result<u32, String> {
        if workspace.is_some() {
            return Err("this launcher mounts no workspaces".into());
        }
        self.launch_for(app_id, embed, channel, parent_uid)
    }
    /// A [`catalogue::Provider::Pinned`] role's app for the parent running
    /// as `parent_uid`: its role entry, as the app's own uid in the
    /// parent's person and persona, which the launcher's authority works
    /// out from `parent_uid` alone. One that can't ask refuses.
    fn launch_role(&mut self, app_id: &str, role: &str, embed: EmbedId, channel: UnixStream, parent_uid: u32) -> Result<u32, String> {
        let _ = (app_id, embed, channel, parent_uid);
        Err(format!("this launcher starts no {role} providers"))
    }
    /// End the child's jail.
    fn end(&mut self, embed: EmbedId);
    /// A way to ask how much memory the child's jail uses, outside the
    /// launcher's lock; `None` for a launcher that can't say.
    fn usage(&mut self, embed: EmbedId) -> Option<Box<dyn UsageProbe>> {
        let _ = embed;
        None
    }
}

/// One child's memory use, asked of whoever runs its jail: (resident bytes,
/// smallest cap), or `None` when it can't say now.
pub trait UsageProbe: Send {
    fn ask(&mut self) -> Option<(u64, Option<u64>)>;
}

/// The installed plugins for a person (limend's reads the installed
/// manifests).
pub type PluginList = Box<dyn Fn(&str) -> Vec<proto::PluginInfo> + Send + Sync>;

/// choragusd's attribution tickets (lyra-v1.md §4): an embedded player plays
/// as its parent, and only if the parent holds `audio`.
pub trait Attribution: Send {
    /// A ticket for the instance running as `child_uid` to play for the app
    /// with `parent_uid`, or `None` (refused, or choragusd isn't there).
    fn issue(&mut self, child_uid: u32, parent_uid: u32) -> Option<[u8; 16]>;
    /// The embed ended.
    fn cancel(&mut self, ticket: [u8; 16]);
}

/// uid → (user, app id), from the launch registry.
pub type Resolve = Box<dyn Fn(u32) -> Option<(String, String)> + Send + Sync>;
/// A uid's named persona (`None`: Personal).
pub type PersonaOf = Box<dyn Fn(u32) -> Option<String> + Send + Sync>;
/// A signed Mail launch, including a distinct success for Personal.
pub type SmimeMail = Box<dyn Fn(u32) -> Option<Option<String>> + Send + Sync>;
/// (user, role) → the app that provides it (the user's default; limen.md §3.2).
pub type Defaults = Box<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;
/// (parent app id, role) → whether its manifest lets it embed the role.
pub type EmbedCheck = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// (person, app id) → whether the share sheet may choose the app as a
/// `share-target` for that person (its installed manifest implements the
/// role; a dev build only for its own person).
pub type TargetCheck = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// (person, app id) → whether the app has a settings pane for that person
/// (its installed manifest implements `app-settings`; a dev build only for
/// its own person).
pub type PaneCheck = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;

type ConnId = u64;

/// A picker asked for a new folder (`Kind::NewFolder`, picker.rs): the
/// folder stays the picker's, and the parent asks for what goes in it one
/// step at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewFolder {
    No,
    Asked,
    /// The picker said `Filling`. `pending`: the step asked and not yet
    /// answered, and whether it is a `Part` (answered with a descriptor).
    Filling { pending: Option<(u32, bool)> },
    /// The parent said `Finish`.
    Finished,
}

struct Embed {
    role: &'static catalogue::Role,
    parent: ConnId,
    parent_uid: u32,
    parent_window: WindowToken,
    /// Stacking among the parent's slots (`Request::z`).
    z: u8,
    child: ConnId,
    /// Known once the child connects (spawned: at launch; system: the provider).
    child_uid: u32,
    spawned: bool,
    /// choragusd's ticket, for a role that plays sound.
    audio_ticket: Option<[u8; 16]>,
    child_window: Option<WindowToken>,
    rect: Option<[f32; 4]>,
    visible: bool,
    bound: bool,
    binding_generation: u64,
    island: Option<crate::web_island::Lifecycle>,
    media_ready: bool,
    attached: bool,
    /// In picture-in-picture: out of the slot, in Forum's `pip` layer.
    pip: bool,
    legacy_selection_sent: bool,
    /// A picker asked for a new folder (`Kind::NewFolder`): its one
    /// directory may come back, once.
    new_folder: NewFolder,
    smime_scope: Option<Option<String>>,
    smime_picker: Option<SmimePicker>,
    /// `REQUEST_PLUGIN`: the plugin's app id.
    plugin: Option<String>,
    /// A contact role (contacts.md §14): what the parent asked first, and
    /// whether the picker has answered (it answers once).
    contact: Option<crate::contacts::ToChild>,
    contact_done: bool,
    /// Where it goes ([`catalogue::Role::slot_for`]).
    slot: SlotKind,
    to_child: Rate,
    to_parent: Rate,
}

impl Embed {
    fn slot_kind(&self) -> SlotKind {
        self.slot
    }
}

struct SmimePicker {
    sheet: EmbedId,
    opened: bool,
    delivered: bool,
    finished: bool,
}

const SMIME_PICK_MAX: u64 = 16 * 1024;

#[derive(Default)]
struct Rate { since: Option<Instant>, n: u32, told: bool }

pub(crate) fn step_message_rate(reset_window: bool, n: &mut u32, told: &mut bool) -> (bool, bool) {
    if reset_window {
        *n = 0;
        *told = false;
    }
    *n = n.saturating_add(1);
    if *n <= catalogue::MAX_MESSAGES_PER_SEC {
        return (true, false);
    }
    let first = !*told;
    *told = true;
    (false, first)
}

impl Rate {
    /// Whether one more message fits this second. `first_drop` is set the
    /// first time a message is dropped in a second.
    fn take(&mut self, now: Instant) -> (bool, bool) {
        let reset = self.since.map_or(true, |s| now.duration_since(s) >= Duration::from_secs(1));
        if reset {
            self.since = Some(now);
        }
        step_message_rate(reset, &mut self.n, &mut self.told)
    }
}

/// An event for a connection, with the descriptor that goes with it.
type Out = (u16, Vec<u8>, Option<OwnedFd>);

#[derive(Default)]
struct State {
    next_conn: ConnId,
    next_embed: EmbedId,
    conns: HashMap<ConnId, Sender<Out>>,
    embeds: HashMap<EmbedId, Embed>,
    /// role → the system provider's connection.
    providers: HashMap<&'static str, (ConnId, u32)>,
    mail_sheets: HashMap<(String, Option<String>), (ConnId, u32)>,
    /// parent → the app the person chose for its next `share-target`, and
    /// when (share-sheet.md §3).
    choices: HashMap<ConnId, (String, Option<String>, Instant)>,
    /// When each window last opened a print sheet, within the last minute
    /// (printing.md §5.2).
    print_opens: HashMap<WindowToken, Vec<Instant>>,
    /// Navigator uid → its one warmed engine, waiting for an island
    /// (navigator-islands.md D7).
    standbys: HashMap<u32, Standby>,
    /// Navigator uids whose standby is being launched.
    standby_starting: std::collections::HashSet<u32>,
}

/// An engine started ahead of a press, in its own jail as the Navigator's
/// island uid, that has had no page, fetch socket or frescod connection.
struct Standby {
    embed: EmbedId,
    child_uid: u32,
    /// limend's end of the island channel the engine got as its stdin.
    ours: UnixStream,
    at: Instant,
}

/// A standby nobody used is ended after this, so an idle Navigator does not
/// keep an engine's memory forever.
pub const STANDBY_MAX_AGE: Duration = Duration::from_secs(600);

/// The next standby waits this long after an island is asked for, so its
/// jail, fork and warm-up don't compete with the island's own start, its
/// player and its first frame (on the Mac VM a standby launched at the
/// press delayed a cold island's fork to 141 ms).
pub const STANDBY_REFILL_DELAY: Duration = Duration::from_secs(3);

impl State {
    fn push<T: Serialize>(&self, conn: ConnId, op: u16, ev: &T) {
        if let Some(tx) = self.conns.get(&conn) {
            let _ = tx.send((op, postcard::to_stdvec(ev).expect("encodes"), None));
        }
    }
    /// A message with a descriptor; if the child is gone, the descriptor
    /// is closed with the event.
    fn to_child_fd(&self, e: &Embed, ev: ChildEvent, fd: OwnedFd) {
        if let Some(tx) = self.conns.get(&e.child) {
            let _ = tx.send((op::EV_CHILD, postcard::to_stdvec(&ev).expect("encodes"), Some(fd)));
        }
    }
    fn to_parent(&self, e: &Embed, ev: ParentEvent) { self.push(e.parent, op::EV_PARENT, &ev) }
    /// A message with a descriptor for the parent (a picked file).
    fn to_parent_fd(&self, e: &Embed, ev: ParentEvent, fd: OwnedFd) {
        if let Some(tx) = self.conns.get(&e.parent) {
            let _ = tx.send((op::EV_PARENT, postcard::to_stdvec(&ev).expect("encodes"), Some(fd)));
        }
    }
    fn to_child(&self, e: &Embed, ev: ChildEvent) { self.push(e.child, op::EV_CHILD, &ev) }
}

pub struct Shared {
    state: Mutex<State>,
    compositor: Mutex<Box<dyn Compositor>>,
    launcher: Mutex<Box<dyn Launcher>>,
    resolve: Resolve,
    defaults: Defaults,
    /// System providers known by a fixed system uid rather than a registry
    /// app id (arca-ui runs as `_arca-ui`, not as a Portcullis app).
    system_uids: Mutex<HashMap<&'static str, u32>>,
    /// A uid's persona, from the launch registry (`None`: Personal).
    persona: Mutex<Option<PersonaOf>>,
    mail_sheet_provider: Mutex<Option<Box<dyn Fn(u32) -> bool + Send + Sync>>>,
    smime_mail: Mutex<Option<SmimeMail>>,
    attribution: Mutex<Option<Box<dyn Attribution>>>,
    /// How long after an island the next standby is launched.
    standby_delay: Mutex<Duration>,
    /// Without one (tests), any app may embed any role.
    embed_check: Mutex<Option<EmbedCheck>>,
    /// Without one (tests), the share sheet may choose any app.
    target_check: Mutex<Option<TargetCheck>>,
    /// Without one (tests), any app has a settings pane.
    pane_check: Mutex<Option<PaneCheck>>,
    /// Without one (tests), any app is a plugin.
    plugin_check: Mutex<Option<PaneCheck>>,
    /// Without one (tests), none are listed.
    plugin_list: Mutex<Option<PluginList>>,
}

impl Shared {
    pub fn new(compositor: Box<dyn Compositor>, launcher: Box<dyn Launcher>, resolve: Resolve, defaults: Defaults) -> Arc<Self> {
        // Embed ids start somewhere unguessable-ish; ownership is what
        // protects them, the id only names them.
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        let state = State { next_embed: seed | 1, ..State::default() };
        Arc::new(Self {
            state: Mutex::new(state),
            compositor: Mutex::new(compositor),
            launcher: Mutex::new(launcher),
            resolve,
            defaults,
            system_uids: Mutex::new(HashMap::new()),
            persona: Mutex::new(None),
            mail_sheet_provider: Mutex::new(None),
            smime_mail: Mutex::new(None),
            attribution: Mutex::new(None),
            standby_delay: Mutex::new(STANDBY_REFILL_DELAY),
            embed_check: Mutex::new(None),
            target_check: Mutex::new(None),
            pane_check: Mutex::new(None),
            plugin_check: Mutex::new(None),
            plugin_list: Mutex::new(None),
        })
    }

    /// Recognise the system provider `app` (a catalogue `Provider::System`)
    /// by `uid`, for a service that isn't a registry app.
    pub fn set_system_uid(&self, app: &'static str, uid: u32) {
        self.system_uids.lock().unwrap().insert(app, uid);
    }

    /// How a parent's persona is found, for [`catalogue::PERSONA_ROLES`].
    /// Without one every parent counts as Personal.
    pub fn set_persona_lookup(&self, f: PersonaOf) {
        *self.persona.lock().unwrap() = Some(f);
    }

    /// Only the Navigator signed by the configured web broker publisher can frame Mail sign-in.
    pub fn set_mail_sheet_provider(&self, check: Box<dyn Fn(u32) -> bool + Send + Sync>) {
        *self.mail_sheet_provider.lock().unwrap() = Some(check);
    }

    pub fn set_smime_mail(&self, resolve: SmimeMail) {
        *self.smime_mail.lock().unwrap() = Some(resolve);
    }

    /// Where attribution tickets come from (choragusd). Without one, an
    /// embedded player gets no ticket and so plays nothing.
    pub fn set_attribution(&self, a: Box<dyn Attribution>) {
        *self.attribution.lock().unwrap() = Some(a);
    }

    /// How long after an island its Navigator's next standby is launched
    /// (default [`STANDBY_REFILL_DELAY`]).
    pub fn set_standby_delay(&self, d: Duration) {
        *self.standby_delay.lock().unwrap() = d;
    }

    /// Whether a warmed engine is waiting for `uid`'s next island.
    pub fn standby_ready(&self, uid: u32) -> bool {
        self.state.lock().unwrap().standbys.contains_key(&uid)
    }

    /// Who may embed what: limend's is the installed manifests' `embeds`
    /// ([`crate::manifests::Installed::may_embed`]).
    pub fn set_embed_check(&self, c: EmbedCheck) {
        *self.embed_check.lock().unwrap() = Some(c);
    }

    /// Which apps the share sheet may choose: limend's is the installed
    /// manifests' `[roles] implements` ([`crate::manifests::Installed::may_target`]).
    pub fn set_target_check(&self, c: TargetCheck) {
        *self.target_check.lock().unwrap() = Some(c);
    }

    /// Which apps have a settings pane: limend's is the installed
    /// manifests' `[roles] implements` ([`crate::manifests::Installed::may_provide`]).
    pub fn set_pane_check(&self, c: PaneCheck) {
        *self.pane_check.lock().unwrap() = Some(c);
    }

    /// Which apps are plugins (`editor-extension`) for a person: limend's
    /// is the installed manifests' `[roles] implements`.
    pub fn set_plugin_check(&self, c: PaneCheck) {
        *self.plugin_check.lock().unwrap() = Some(c);
    }

    pub fn set_plugin_list(&self, l: PluginList) {
        *self.plugin_list.lock().unwrap() = Some(l);
    }

    /// Live embeds (tests and logs).
    pub fn embeds(&self) -> usize { self.state.lock().unwrap().embeds.len() }
}

/// Serve one client: a parent, or a system provider. `uid` is the peer's.
pub fn serve(conn: Connection, uid: u32, shared: Arc<Shared>) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let id = {
        let mut st = shared.state.lock().unwrap();
        st.next_conn += 1;
        let id = st.next_conn;
        st.conns.insert(id, tx);
        id
    };
    run(conn, uid, id, rx, shared)
}

fn run(mut conn: Connection, uid: u32, id: ConnId, rx: Receiver<Out>, shared: Arc<Shared>) -> io::Result<()> {
    let mut fresh = true;
    let mut navigator_ui = false;
    let r = (|| -> io::Result<()> {
        loop {
            while let Ok((op, payload, fd)) = rx.try_recv() {
                match fd {
                    Some(fd) => conn.send_message_with_fds(proto::CLASS, op, flag::ASYNC_EVENT, &payload, &[fd.as_raw_fd()])?,
                    None => conn.send_message(proto::CLASS, op, flag::ASYNC_EVENT, &payload)?,
                }
            }
            let Some(m) = conn.recv_message_or_timeout(Duration::from_millis(20))? else { continue };
            if m.opcode_class != proto::CLASS {
                continue;
            }
            // A SEND_FD's (or EMIT_FD's) descriptor came with the message's
            // first byte, so it is queued by now; only those ops take one.
            let takes = m.op == op::SEND_FD || m.op == op::EMIT_FD;
            let fd = if takes { conn.take_fds(1).and_then(|mut v| v.pop()) } else { None };
            // Descriptors sent with anything else are closed, so none waits
            // to be taken for a later message. (Clients wait for each reply,
            // so a later message's descriptor can't be queued yet.)
            if !takes {
                while conn.take_fds(1).is_some() {}
            }
            let reply = if m.op == op::DELEGATE_NAVIGATOR_UI {
                if fresh && m.payload.is_empty() {
                    navigator_ui = true;
                    Reply::Ok
                } else {
                    Reply::Refused { reason: refusal::MALFORMED }
                }
            } else if navigator_ui && !navigator_ui_operation(&shared, m.op, &m.payload) {
                Reply::Refused { reason: refusal::NOT_PROVIDER }
            } else {
                handle(&shared, id, uid, m.op, &m.payload, fd)
            };
            fresh = false;
            // Events this request caused go after its reply.
            conn.send_message(proto::CLASS, m.op, flag::IS_RESPONSE, &postcard::to_stdvec(&reply).unwrap())?;
        }
    })();
    gone(&shared, id);
    r
}

// The UI receives a broker-opened stream. Keep the restriction on the
// server end so it applies to every duplicate of the delegated descriptor.
// A picker it may ask for only to send it one thing, "Show in Files"
// (scrinium.md §4.5): never an Open, so no file comes back to the UI.
fn navigator_ui_operation(shared: &Arc<Shared>, opc: u16, payload: &[u8]) -> bool {
    let to_picker = |embed: EmbedId| shared.state.lock().unwrap().embeds.get(&embed).is_some_and(|e| e.role.name == "picker");
    match opc {
        op::REQUEST => postcard::from_bytes::<proto::Request>(payload)
            .is_ok_and(|req| matches!(req.role.as_str(), "doc-viewer" | "vpn-sign-in-page" | "credential" | "print" | "picker")),
        op::SEND => postcard::from_bytes::<proto::Send>(payload).is_ok_and(|m| {
            !to_picker(m.embed) || matches!(crate::picker::ToChild::decode(&m.bytes), Some(crate::picker::ToChild::Show { .. }))
        }),
        op::SEND_FD => postcard::from_bytes::<proto::Send>(payload).is_ok_and(|m| !to_picker(m.embed)),
        op::PLACE | op::DETACH | op::SET_VISIBLE => true,
        _ => false,
    }
}

fn handle(shared: &Arc<Shared>, conn: ConnId, uid: u32, opc: u16, payload: &[u8], fd: Option<OwnedFd>) -> Reply {
    fn de<'a, T: serde::Deserialize<'a>>(b: &'a [u8]) -> Result<T, Reply> {
        postcard::from_bytes(b).map_err(|_| Reply::Refused { reason: refusal::MALFORMED })
    }
    let r = (|| -> Result<Reply, Reply> {
        match opc {
            op::REQUEST => request(shared, conn, uid, de(payload)?, Via::Plain),
            op::REQUEST_APP_SETTINGS => {
                let a: proto::AppSettings = de(payload)?;
                request(shared, conn, uid, proto::Request { role: "app-settings".into(), window: a.window, z: a.z },
                        Via::Pane { app: a.app, persona: a.persona })
            }
            op::REQUEST_PLUGIN => {
                let p: proto::Plugin = de(payload)?;
                request(shared, conn, uid, proto::Request { role: "editor-extension".into(), window: p.window, z: p.z },
                        Via::Plugin { app: p.app, workspace: p.workspace })
            }
            op::LIST_PLUGINS => {
                // Only a parent that may start plugins learns which there are.
                let Some((user, app)) = (shared.resolve)(uid) else { return Err(Reply::Refused { reason: refusal::NOT_AN_APP }) };
                if !shared.embed_check.lock().unwrap().as_ref().is_none_or(|check| check(&app, "editor-extension")) {
                    return Err(Reply::Refused { reason: refusal::NOT_EMBEDDABLE });
                }
                let mut plugins = shared.plugin_list.lock().unwrap().as_ref().map(|l| l(&user)).unwrap_or_default();
                plugins.truncate(catalogue::MAX_PLUGINS);
                Ok(Reply::Plugins { plugins })
            }
            op::REQUEST_SMIME_PICKER => {
                let (sheet, window) = de(payload)?;
                request_smime_picker(shared, conn, uid, sheet, window)
            }
            op::REQUEST_ISLAND => {
                let (window, z) = de(payload)?;
                crate::start_trace("limend", "request-island", &format!("uid={uid}"));
                request(shared, conn, uid, proto::Request { role: "web-island".into(), window, z }, Via::Island(Island::Part))
            }
            op::REQUEST_PAGE_ISLAND => {
                let (window, z) = de(payload)?;
                crate::start_trace("limend", "request-page-island", &format!("uid={uid}"));
                request(shared, conn, uid, proto::Request { role: "web-island".into(), window, z }, Via::Island(Island::Page))
            }
            op::REQUEST_SCENE => {
                let (window, z) = de(payload)?;
                request(shared, conn, uid, proto::Request { role: "scene".into(), window, z }, Via::Scene { under: false })
            }
            op::REQUEST_SCENE_UNDER => {
                let (window, z) = de(payload)?;
                request(shared, conn, uid, proto::Request { role: "scene".into(), window, z }, Via::Scene { under: true })
            }
            op::PLACE => {
                let p: proto::Place = de(payload)?;
                if !valid_place_rect(p.rect) {
                    return Err(Reply::Refused { reason: refusal::MALFORMED });
                }
                as_parent(shared, conn, p.embed, |e| e.rect = p.rect)
            }
            op::SET_VISIBLE => {
                let v: proto::SetVisible = de(payload)?;
                as_parent(shared, conn, v.embed, |e| e.visible = v.visible)
            }
            op::SEND => {
                let s: proto::Send = de(payload)?;
                send(shared, conn, s, None)
            }
            op::SEND_FD => {
                let s: proto::Send = de(payload)?;
                // A SEND_FD without its descriptor is malformed.
                let fd = fd.ok_or(Reply::Refused { reason: refusal::MALFORMED })?;
                send(shared, conn, s, Some(fd))
            }
            op::DETACH => {
                let d: proto::Detach = de(payload)?;
                let mut st = shared.state.lock().unwrap();
                if st.embeds.get(&d.embed).map(|e| e.parent) != Some(conn) {
                    return Err(Reply::Refused { reason: refusal::NOT_YOURS });
                }
                let e = st.embeds.remove(&d.embed).unwrap();
                end(shared, &mut st, d.embed, e, true);
                Ok(Reply::Ok)
            }
            op::PROVIDE => provide(shared, conn, uid, de(payload)?),
            op::READY => {
                let r: proto::Ready = de(payload)?;
                ready(shared, conn, r.embed, r.window)
            }
            op::EMIT => emit(shared, conn, de(payload)?, None),
            op::EMIT_FD => {
                let m: proto::Emit = de(payload)?;
                let fd = fd.ok_or(Reply::Refused { reason: refusal::MALFORMED })?;
                emit(shared, conn, m, Some(fd))
            }
            op::PIP => pip(shared, conn, de(payload)?),
            op::SPEND_PRESS => spend_press(shared, conn, de(payload)?),
            op::USAGE => usage(shared, conn, de(payload)?),
            op::CHOOSE => choose(shared, conn, de(payload)?),
            op::SPEND_SHOW => spend_show(shared, conn, de(payload)?),
            op::FOCUS_OUT => {
                let f: proto::FocusOut = de(payload)?;
                let st = shared.state.lock().unwrap();
                match st.embeds.get(&f.embed) {
                    Some(e) if e.child == conn => {
                        st.to_parent(e, ParentEvent::FocusOut { embed: f.embed, forward: f.forward });
                        Ok(Reply::Ok)
                    }
                    _ => Err(Reply::Refused { reason: refusal::NOT_YOURS }),
                }
            }
            op::FOCUS_IN => {
                let f: proto::FocusIn = de(payload)?;
                let st = shared.state.lock().unwrap();
                match st.embeds.get(&f.embed) {
                    Some(e) if e.parent == conn && e.attached => {
                        st.to_child(e, ChildEvent::FocusIn { embed: f.embed, forward: f.forward });
                        Ok(Reply::Ok)
                    }
                    Some(e) if e.parent == conn => Err(Reply::Refused { reason: refusal::NOT_ATTACHED }),
                    _ => Err(Reply::Refused { reason: refusal::NOT_YOURS }),
                }
            }
            _ => Err(Reply::Refused { reason: refusal::MALFORMED }),
        }
    })();
    r.unwrap_or_else(|e| e)
}

/// Which engine an island request starts (navigator-islands.md I6.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Island {
    /// A part of a page (a widget, a live page's frame): held to
    /// [`crate::web_island::PART_MEMORY_MB`], and may take a standby, which
    /// is launched with that limit.
    Part,
    /// A whole live page: the engine manifest's own memory limit; never a
    /// standby, whose limit is a part's.
    Page,
}

/// How a request came: which op, and what it named.
enum Via {
    /// `REQUEST`.
    Plain,
    /// `REQUEST_ISLAND` or `REQUEST_PAGE_ISLAND`.
    Island(Island),
    /// `REQUEST_SCENE` or `REQUEST_SCENE_UNDER`.
    Scene { under: bool },
    /// `REQUEST_APP_SETTINGS`: the app and persona Curia named.
    Pane { app: String, persona: String },
    /// `REQUEST_PLUGIN`: the plugin the parent named.
    Plugin { app: String, workspace: Option<String> },
}

pub(crate) fn valid_place_rect(rect: Option<[f32; 4]>) -> bool {
    let Some(r) = rect else { return true };
    r[0].is_finite()
        && r[1].is_finite()
        && r[2].is_finite()
        && r[3].is_finite()
        && r[2] > 0.0
        && r[3] > 0.0
}

pub(crate) fn plausible_workspace_bytes(w: &[u8]) -> bool {
    if w.is_empty() || w.len() > 32 {
        return false;
    }
    if !(w[0].is_ascii_lowercase() || w[0].is_ascii_digit()) {
        return false;
    }
    let mut i = 1usize;
    while i < w.len() {
        let c = w[i];
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') {
            return false;
        }
        i += 1;
    }
    true
}

/// A workspace's name as portcullisd makes them: 1–32 of `a-z0-9-`,
/// starting with a letter or digit.
fn plausible_workspace(w: &str) -> bool {
    plausible_workspace_bytes(w.as_bytes())
}

fn request(shared: &Arc<Shared>, conn: ConnId, uid: u32, req: proto::Request, via: Via) -> Result<Reply, Reply> {
    let with_wire = matches!(via, Via::Scene { .. });
    let under = matches!(via, Via::Scene { under: true });
    let island = match via { Via::Island(i) => Some(i), _ => None };
    let (plugin, workspace) = match &via { Via::Plugin { app, workspace } => (Some(app.clone()), workspace.clone()), _ => (None, None) };
    let pane = match via { Via::Pane { app, persona } => Some((app, persona)), _ => None };
    let with_fetch = island.is_some();
    // A scene embed is its private channel: the role comes only by its own
    // op, and that op asks for nothing else.
    if (req.role == "scene") != with_wire {
        return Err(Reply::Refused { reason: refusal::MALFORMED });
    }
    let refuse = |reason| Err(Reply::Refused { reason });
    let print_pin = req.role == "credential"
        && shared.system_uids.lock().unwrap().get(catalogue::PRELUM) == Some(&uid);
    let (user, app) = if print_pin {
        (String::new(), catalogue::PRELUM.into())
    } else {
        let Some(identity) = (shared.resolve)(uid) else { return refuse(refusal::NOT_AN_APP) };
        identity
    };
    let Some(role) = catalogue::role(&req.role) else { return refuse(refusal::UNKNOWN_ROLE) };
    let Some(slot) = role.slot_for(under) else { return refuse(refusal::MALFORMED) };
    let smime_scope = if matches!(role.name, "smime-provision" | "smime-legacy-read") {
        let valid = shared.smime_mail.lock().unwrap().as_ref().and_then(|resolve| resolve(uid));
        if app != "org.atrium.mail" || valid.is_none() {
            return refuse(refusal::NOT_AN_APP);
        }
        valid
    } else {
        None
    };
    // A chosen role needs no `embeds` of its own: the choice can only come
    // from a share sheet the parent opened, which did need it.
    if let (Provider::System(_) | Provider::Worker(_) | Provider::User | Provider::Named | Provider::Plugin | Provider::Pinned(_), Some(check)) = (role.provider, shared.embed_check.lock().unwrap().as_ref()) {
        if !print_pin && !check(&app, role.name) {
            eprintln!("limend: {app} (uid {uid}) may not embed {}: not in its manifest's embeds", role.name);
            return refuse(refusal::NOT_EMBEDDABLE);
        }
    }
    // A pane: only Settings asks, only through its own op, and only for an
    // app that has one for this person; the launcher decides the persona.
    if (role.provider == Provider::Named) != pane.is_some() || (role.provider == Provider::Plugin) != plugin.is_some() {
        return refuse(refusal::NO_PROVIDER);
    }
    // A plugin: any the parent names, if it is one for the parent's person.
    if let Some(named) = &plugin {
        let ok = crate::manifests::plausible_id(named)
            && shared.plugin_check.lock().unwrap().as_ref().is_none_or(|check| check(&user, named));
        if !ok {
            eprintln!("limend: {app} (uid {uid}) asked for plugin {named:?}: not one");
            return refuse(refusal::NO_PLUGIN);
        }
        // Whether the parent picked it is portcullisd's to check; a name
        // that can't be a workspace's goes no further.
        if workspace.as_deref().is_some_and(|w| !plausible_workspace(w)) {
            return refuse(refusal::MALFORMED);
        }
    }
    if let Some((named, persona)) = &pane {
        let ok = app == catalogue::CURIA && crate::manifests::plausible_id(named) && plausible_persona(persona)
            && shared.pane_check.lock().unwrap().as_ref().is_none_or(|check| check(&user, named));
        if !ok {
            eprintln!("limend: {app} (uid {uid}) asked for {named:?}'s settings in {persona:?}: refused");
            return refuse(refusal::NO_PANE);
        }
    }
    let mut st = shared.state.lock().unwrap();
    if st.embeds.values().filter(|e| e.parent == conn).count() >= catalogue::MAX_EMBEDS_PER_PARENT {
        return refuse(refusal::TOO_MANY);
    }
    if (role.name == "navigator-inbox-page" || with_fetch) && (app != "org.atrium.navigator" ||
        !shared.mail_sheet_provider.lock().unwrap().as_ref().is_some_and(|check| check(uid))) {
        return refuse(refusal::NOT_PROVIDER);
    }
    if role.name == "vpn-sign-in-page" {
        let signed = shared.mail_sheet_provider.lock().unwrap().as_ref().is_some_and(|check| check(uid));
        let persona = shared.persona.lock().unwrap().as_ref().and_then(|lookup| lookup(uid));
        if app != "org.atrium.navigator" || !signed || persona.as_deref() != Some("vpn") {
            return refuse(refusal::NOT_PROVIDER);
        }
    }
    if role.slot == SlotKind::SignInPage && !st.embeds.values().any(|sheet|
        sheet.role.name == "mail-sign-in" && sheet.child_uid == uid && sheet.child_window == Some(req.window)
    ) {
        return refuse(refusal::NOT_PROVIDER);
    }
    // One pane per Settings window: a new one replaces the last (Curia
    // detaches it first).
    if pane.is_some() && st.embeds.values().any(|e| e.role.name == "app-settings" && e.parent_window == req.window) {
        return refuse(refusal::TOO_MANY);
    }
    // One of each plugin per Artifex window.
    if let Some(named) = &plugin {
        if st.embeds.values().any(|e| e.parent == conn && e.parent_window == req.window && e.plugin.as_deref() == Some(named.as_str())) {
            return refuse(refusal::TOO_MANY);
        }
    }
    if role.name == "print" {
        // One print sheet per window, and a window that keeps opening it
        // is slowed (printing.md §5.2).
        if st.embeds.values().any(|e| e.role.name == "print" && e.parent_window == req.window) {
            return refuse(refusal::TOO_MANY);
        }
        let now = Instant::now();
        let opens = st.print_opens.entry(req.window).or_default();
        opens.retain(|t| now.duration_since(*t) < catalogue::PRINT_WINDOW);
        if opens.len() >= catalogue::PRINT_FREE && opens.last().is_some_and(|t| now.duration_since(*t) < catalogue::PRINT_SLOWED) {
            return refuse(refusal::RATE);
        }
        let stale: Vec<WindowToken> = st.print_opens.iter().filter(|(_, v)| v.iter().all(|t| now.duration_since(*t) >= catalogue::PRINT_WINDOW)).map(|(k, _)| *k).collect();
        for k in stale {
            st.print_opens.remove(&k);
        }
    }
    st.next_embed = st.next_embed.wrapping_add(1);
    let mut embed = st.next_embed;
    let mut broker_fetch = None;
    let mut scene_wire = None;
    let (child, child_uid, spawned) = match role.provider {
        Provider::System(_) if role.name == "mail-sign-in" => {
            if app != "org.atrium.mail" { return refuse(refusal::NOT_AN_APP); }
            let persona = shared.persona.lock().unwrap().as_ref().and_then(|f| f(uid));
            match st.mail_sheets.get(&(user.clone(), persona)) {
                Some(&(c, u)) => (c, u, false),
                None => return refuse(refusal::NO_PROVIDER),
            }
        }
        Provider::System(_) => match st.providers.get(role.name) {
            Some(&(c, u)) => (c, u, false),
            None => return refuse(refusal::NO_PROVIDER),
        },
        Provider::Worker(_) | Provider::User | Provider::Chosen | Provider::Named | Provider::Plugin | Provider::Pinned(_) => {
            let provider = match role.provider {
                Provider::Worker(app) | Provider::Pinned(app) => Some((app.to_string(), None)),
                Provider::Named => pane.clone().map(|(a, p)| (a, Some(p))),
                Provider::Plugin => plugin.clone().map(|a| (a, None)),
                Provider::Chosen => match st.choices.remove(&conn) {
                    Some((app, persona, at)) if at.elapsed() <= Duration::from_millis(catalogue::CHOICE_MS) => Some((app, persona)),
                    _ => None,
                },
                _ => (shared.defaults)(&user, role.name).map(|a| (a, None)),
            };
            let Some((provider, persona)) = provider else { return refuse(refusal::NO_PROVIDER) };
            // A warmed engine for this Navigator takes the island if it is
            // still there; otherwise it starts cold, as before.
            let warm = if island == Some(Island::Part) { take_standby(shared, &mut st, uid) } else { None };
            let (ours, theirs, warm_uid) = match warm {
                Some((standby, broker)) => {
                    embed = standby.embed;
                    broker_fetch = Some(broker);
                    (standby.ours, None, Some(standby.child_uid))
                }
                None => {
                    let (a, b) = UnixStream::pair().map_err(|_| Reply::Refused { reason: refusal::LAUNCH_FAILED })?;
                    (a, Some(b), None)
                }
            };
            let (tx, rx) = mpsc::channel();
            st.next_conn += 1;
            let id = st.next_conn;
            st.conns.insert(id, tx);
            let launched = if let Some(u) = warm_uid {
                Ok(u)
            } else if with_fetch {
                let theirs = theirs.expect("a cold launch has a channel");
                UnixStream::pair().map_err(|e| e.to_string()).and_then(|(broker, worker)| {
                    broker_fetch = Some(broker);
                    let memory_mb = (island == Some(Island::Part)).then_some(crate::web_island::PART_MEMORY_MB);
                    shared.launcher.lock().unwrap().launch_island(embed, theirs, uid, worker, memory_mb)
                })
            } else if with_wire {
                let theirs = theirs.expect("a cold launch has a channel");
                UnixStream::pair().map_err(|e| e.to_string()).and_then(|(parents, workers)| {
                    scene_wire = Some(parents);
                    shared.launcher.lock().unwrap().launch_scene(embed, theirs, uid, workers)
                })
            } else {
                let theirs = theirs.expect("a cold launch has a channel");
                match &persona {
                    None if matches!(role.provider, Provider::Pinned(_)) => shared.launcher.lock().unwrap().launch_role(&provider, role.name, embed, theirs, uid),
                    Some(p) if pane.is_some() => shared.launcher.lock().unwrap().launch_settings(&provider, embed, theirs, uid, p),
                    Some(p) => shared.launcher.lock().unwrap().launch_in(&provider, embed, theirs, uid, p),
                    None if plugin.is_some() => shared.launcher.lock().unwrap().launch_plugin(&provider, embed, theirs, uid, workspace.as_deref()),
                    None => shared.launcher.lock().unwrap().launch_for(&provider, embed, theirs, uid),
                }
            };
            let child_uid = match launched {
                Ok(u) => u,
                Err(e) => {
                    eprintln!("limend: launching {provider} for {}: {e}", role.name);
                    st.conns.remove(&id);
                    return refuse(refusal::LAUNCH_FAILED);
                }
            };
            // The child's only way to frescod: an embed-only connection,
            // handed over on its channel before anything else is sent.
            let handed = shared.compositor.lock().unwrap().embed_connection(child_uid)
                .map_err(|r| format!("frescod refused an embed connection ({r})"))
                .and_then(|f| {
                    use std::os::fd::AsRawFd;
                    portcullis_ipc::send_fds(&ours, &[f.as_raw_fd()]).map_err(|e| e.to_string())
                });
            if with_fetch && handed.is_ok() { crate::start_trace("limend", "embed-handed", &provider) }
            if let Err(e) = handed {
                eprintln!("limend: {provider} for {}: {e}", role.name);
                shared.launcher.lock().unwrap().end(embed);
                st.conns.remove(&id);
                return refuse(refusal::LAUNCH_FAILED);
            }
            let sh = shared.clone();
            let conn = Connection::wrap(ours).map_err(|_| Reply::Refused { reason: refusal::LAUNCH_FAILED })?;
            std::thread::spawn(move || { let _ = run(conn, child_uid, id, rx, sh); });
            (id, child_uid, true)
        }
    };
    // A player's ticket: choragusd checks the parent's `audio` grant. Only a
    // spawned child, whose uid limend knows from its own launch. Asked for
    // after the embed exists, off this lock: choragusd may take seconds to
    // answer or be absent (its connect waits up to 2 s), and limend's whole
    // state, and the parent's reply, must not wait on it (navigator-islands.md
    // "I5 Start trace": the island's first request came 2 s late).
    let wants_ticket = spawned && catalogue::AUDIO_ROLES.contains(&role.name);
    let e = Embed {
        role, parent: conn, parent_uid: uid, parent_window: req.window, z: req.z, child, child_uid, spawned, audio_ticket: None,
        child_window: None, rect: None, visible: true, bound: false, binding_generation: 0, island: with_fetch.then(Default::default), media_ready: false, attached: false, pip: false,
        legacy_selection_sent: false, new_folder: NewFolder::No, smime_scope, smime_picker: None, plugin: plugin.clone(), contact: None, contact_done: false, slot,
        to_child: Rate::default(), to_parent: Rate::default(),
    };
    st.to_child(&e, ChildEvent::Attach { embed, role: role.name.into(), parent_app: app, parent_uid: uid });
    if let Some(persona) = e.smime_scope.clone() {
        st.to_child(&e, ChildEvent::ParentPersona { embed, persona });
    } else if catalogue::PERSONA_ROLES.contains(&role.name) {
        let persona = shared.persona.lock().unwrap().as_ref().and_then(|f| f(uid));
        st.to_child(&e, ChildEvent::ParentPersona { embed, persona });
    }
    if role.name == "print" {
        st.print_opens.entry(req.window).or_default().push(Instant::now());
    }
    if let Some(socket) = broker_fetch {
        st.to_parent_fd(&e, ParentEvent::IslandFetch { embed }, socket.into());
    }
    if let Some(socket) = scene_wire {
        st.to_parent_fd(&e, ParentEvent::SceneWire { embed }, socket.into());
    }
    st.embeds.insert(embed, e);
    if with_fetch {
        refill_standby(shared, &mut st, uid);
    }
    if wants_ticket {
        let sh = shared.clone();
        std::thread::spawn(move || issue_audio_ticket(&sh, embed, child_uid, uid));
    }
    Ok(Reply::Embed { embed })
}

/// Take `uid`'s standby, if one is warm and young enough, and hand it its
/// fetch socket: the first thing on its channel, before the frescod
/// connection. Returns the standby and the broker's end of the socket.
fn take_standby(shared: &Arc<Shared>, st: &mut State, uid: u32) -> Option<(Standby, UnixStream)> {
    let standby = st.standbys.remove(&uid)?;
    let fail = |why: String| {
        eprintln!("limend: standby engine {:016x} for uid {uid}: {why}; starting cold", standby.embed);
        shared.launcher.lock().unwrap().end(standby.embed);
    };
    if standby.at.elapsed() >= STANDBY_MAX_AGE {
        fail("too old".into());
        return None;
    }
    let (broker, worker) = match UnixStream::pair() {
        Ok(p) => p,
        Err(e) => { fail(e.to_string()); return None; }
    };
    use std::os::fd::AsRawFd;
    if let Err(e) = portcullis_ipc::send_fds(&standby.ours, &[worker.as_raw_fd()]) {
        // The engine is gone (it crashed or was ended while waiting).
        fail(format!("handing over its fetch socket: {e}"));
        return None;
    }
    crate::start_trace("limend", "standby-assigned", &format!("{:016x}", standby.embed));
    Some((standby, broker))
}

/// Start the next standby for `uid` in the background, unless one is there
/// or on its way. Off the state lock: the launch is a portcullisd round trip.
fn refill_standby(shared: &Arc<Shared>, st: &mut State, uid: u32) {
    if st.standbys.contains_key(&uid) || !st.standby_starting.insert(uid) {
        return;
    }
    st.next_embed = st.next_embed.wrapping_add(1);
    let embed = st.next_embed;
    let sh = shared.clone();
    let delay = *shared.standby_delay.lock().unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let launched = UnixStream::pair().map_err(|e| e.to_string()).and_then(|(ours, theirs)| {
            sh.launcher.lock().unwrap().launch_island_standby(embed, theirs, uid).map(|child_uid| (ours, child_uid))
        });
        let mut st = sh.state.lock().unwrap();
        st.standby_starting.remove(&uid);
        match launched {
            Ok((ours, child_uid)) => {
                st.standbys.insert(uid, Standby { embed, child_uid, ours, at: Instant::now() });
            }
            Err(e) => {
                eprintln!("limend: no standby engine for uid {uid}: {e}");
                return;
            }
        }
        drop(st);
        // Ended if still unused when it ages out.
        std::thread::sleep(STANDBY_MAX_AGE);
        let mut st = sh.state.lock().unwrap();
        if st.standbys.get(&uid).is_some_and(|s| s.embed == embed) {
            st.standbys.remove(&uid);
            drop(st);
            sh.launcher.lock().unwrap().end(embed);
        }
    });
}

/// Ask choragusd for a player's ticket and hand it over, if the embed is
/// still the same child by then; otherwise the ticket is cancelled at once.
fn issue_audio_ticket(shared: &Arc<Shared>, embed: EmbedId, child_uid: u32, parent_uid: u32) {
    let ticket = shared.attribution.lock().unwrap().as_mut().and_then(|a| a.issue(child_uid, parent_uid));
    let Some(ticket) = ticket else { return };
    {
        let mut st = shared.state.lock().unwrap();
        let taken = match st.embeds.get_mut(&embed) {
            Some(e) if e.child_uid == child_uid && e.audio_ticket.is_none() => {
                e.audio_ticket = Some(ticket);
                true
            }
            _ => false,
        };
        if taken {
            let e = &st.embeds[&embed];
            st.to_child(e, ChildEvent::AudioTicket { embed, ticket });
            return;
        }
    }
    if let Some(a) = shared.attribution.lock().unwrap().as_mut() {
        a.cancel(ticket);
    }
}

fn request_smime_picker(shared: &Arc<Shared>, conn: ConnId, uid: u32, sheet: EmbedId, window: WindowToken) -> Result<Reply, Reply> {
    let refuse = |reason| Err(Reply::Refused { reason });
    if shared.system_uids.lock().unwrap().get(catalogue::ARCA) != Some(&uid) {
        return refuse(refusal::NOT_PROVIDER);
    }
    let mut st = shared.state.lock().unwrap();
    let Some(outer) = st.embeds.get(&sheet).filter(|outer| {
        outer.role.name == "smime-provision" && outer.bound && outer.visible && outer.child_uid == uid && outer.child_window == Some(window)
    }) else {
        return refuse(refusal::NOT_ATTACHED);
    };
    let Some(persona) = outer.smime_scope.clone() else {
        return refuse(refusal::NOT_PROVIDER);
    };
    if shared.smime_mail.lock().unwrap().as_ref().and_then(|resolve| resolve(outer.parent_uid)) != Some(persona.clone()) {
        return refuse(refusal::NOT_PROVIDER);
    }
    if st.embeds.values().any(|e| e.smime_picker.as_ref().is_some_and(|pick| pick.sheet == sheet)) {
        return refuse(refusal::TOO_MANY);
    }
    let Some(&(child, child_uid)) = st.providers.get("picker") else {
        return refuse(refusal::NO_PROVIDER);
    };
    let role = catalogue::role("picker").expect("catalogued picker");
    st.next_embed = st.next_embed.wrapping_add(1);
    let embed = st.next_embed;
    let e = Embed {
        role, parent: conn, parent_uid: uid, parent_window: window, z: 0, child, child_uid,
        spawned: false, audio_ticket: None, child_window: None, rect: None, visible: true,
        bound: false, binding_generation: 0, island: None, media_ready: false, attached: false, pip: false,
        legacy_selection_sent: false, new_folder: NewFolder::No, smime_scope: None,
        smime_picker: Some(SmimePicker { sheet, opened: false, delivered: false, finished: false }), plugin: None,
        contact: None, contact_done: false, slot: SlotKind::SmimePicker,
        to_child: Rate::default(), to_parent: Rate::default(),
    };
    st.to_child(&e, ChildEvent::Attach { embed, role: "picker".into(), parent_app: catalogue::ARCA.into(), parent_uid: uid });
    st.to_child(&e, ChildEvent::ParentPersona { embed, persona });
    st.embeds.insert(embed, e);
    Ok(Reply::Embed { embed })
}

fn as_parent(shared: &Arc<Shared>, conn: ConnId, embed: EmbedId, f: impl FnOnce(&mut Embed)) -> Result<Reply, Reply> {
    let mut st = shared.state.lock().unwrap();
    match st.embeds.get_mut(&embed) {
        Some(e) if e.parent == conn => f(e),
        _ => return Err(Reply::Refused { reason: refusal::NOT_YOURS }),
    }
    rebind(shared, &mut st, embed);
    Ok(Reply::Ok)
}

fn ready(shared: &Arc<Shared>, conn: ConnId, embed: EmbedId, window: WindowToken) -> Result<Reply, Reply> {
    let mut st = shared.state.lock().unwrap();
    match st.embeds.get_mut(&embed) {
        Some(e) if e.child == conn => {
            if e.role.name == "web-island" && e.child_window.is_some_and(|old| old != window) {
                return Err(Reply::Refused { reason: refusal::MALFORMED });
            }
            e.child_window = Some(window);
        }
        _ => return Err(Reply::Refused { reason: refusal::NOT_YOURS }),
    }
    rebind(shared, &mut st, embed);
    Ok(Reply::Ok)
}

/// Bring frescod's slot in line with what the parent and child have said.
fn rebind(shared: &Arc<Shared>, st: &mut State, embed: EmbedId) {
    let Some(e) = st.embeds.get(&embed) else { return };
    // In PiP the window is Forum's: the slot's place and visibility are
    // kept for its return, and a hidden slot suspends nothing (§3.2).
    if e.pip {
        return;
    }
    let want = match (e.visible, e.rect, e.child_window) {
        (true, Some(r), Some(c)) => Some((r, c)),
        _ => None,
    };
    let mut comp = shared.compositor.lock().unwrap();
    match want {
        Some((rect, child)) => match comp.bind(e.parent_window, child, e.slot_kind(), Some(rect), e.z) {
            // frescod names the owners: each window must be its side's.
            Ok((pu, cu)) if pu == e.parent_uid && cu == e.child_uid => {
                let e = st.embeds.get_mut(&embed).unwrap();
                let (was_bound, was_attached) = (e.bound, e.attached);
                if !was_bound { e.binding_generation += 1; }
                let generation = e.binding_generation;
                e.bound = true;
                e.attached = true;
                let e = &st.embeds[&embed];
                if !was_bound && e.role.name == "web-island" {
                    match comp.watch_island_stop(e.parent_window, child) {
                        Ok(Some(mut stop)) => {
                            let shared = shared.clone();
                            std::thread::spawn(move || {
                                use std::io::Read;
                                let mut byte = [0];
                                if stop.read_exact(&mut byte).is_err() || byte != [1] { return; }
                                let mut st = shared.state.lock().unwrap();
                                if st.embeds.get(&embed).is_some_and(|e| e.bound && e.binding_generation == generation && e.child_window == Some(child)) {
                                    let e = st.embeds.remove(&embed).unwrap();
                                    st.to_parent(&e, ParentEvent::IslandStopped { embed });
                                    end(&shared, &mut st, embed, e, false);
                                }
                            });
                        }
                        Err(err) => eprintln!("limend: island stop control: {err}"),
                        Ok(None) => {}
                    }
                }
                if !was_attached {
                    st.to_parent(e, ParentEvent::Attached { embed });
                } else if !was_bound {
                    st.to_parent(e, ParentEvent::Resumed { embed });
                    st.to_child(e, ChildEvent::Resumed { embed });
                }
            }
            Ok((pu, cu)) => {
                eprintln!("limend: embed {embed}: windows owned by {pu}/{cu}, not {}/{}", e.parent_uid, e.child_uid);
                let _ = comp.bind(e.parent_window, child, e.slot_kind(), None, e.z);
                drop(comp);
                let e = st.embeds.remove(&embed).unwrap();
                st.to_parent(&e, ParentEvent::ChildLost { embed });
                end(shared, st, embed, e, false);
            }
            Err(reason) => eprintln!("limend: embed {embed}: frescod refused the slot ({reason})"),
        },
        None if e.bound => {
            let child = e.child_window.unwrap();
            let _ = comp.bind(e.parent_window, child, e.slot_kind(), None, e.z);
            let e = st.embeds.get_mut(&embed).unwrap();
            e.bound = false;
            let e = &st.embeds[&embed];
            st.to_parent(e, ParentEvent::Suspended { embed });
            st.to_child(e, ChildEvent::Suspended { embed });
            let end_picker = e.smime_scope.is_some();
            drop(comp);
            if end_picker {
                end_smime_picker(shared, st, embed);
            }
        }
        None => {}
    }
}

/// A parent's message for its child, and on a role that takes one, a
/// descriptor. Every refusal closes the descriptor (it is dropped here).
fn send(shared: &Arc<Shared>, conn: ConnId, s: proto::Send, fd: Option<OwnedFd>) -> Result<Reply, Reply> {
    let mut st = shared.state.lock().unwrap();
    let Some(e) = st.embeds.get_mut(&s.embed).filter(|e| e.parent == conn) else {
        return Err(Reply::Refused { reason: refusal::NOT_YOURS });
    };
    if s.bytes.len() > catalogue::MAX_MESSAGE {
        return Err(Reply::Refused { reason: refusal::TOO_BIG });
    }
    if e.role.name == "smime-legacy-read" {
        // One bounded request per sheet. Arca validates the binding and action.
        let lifecycle = matches!(s.bytes.as_slice(), [1 | 2, 1, 0, 0, 0]);
        let snapshot = (45..=44 + (48 << 10)).contains(&s.bytes.len());
        if e.bound || e.legacy_selection_sent || fd.is_some() || !(lifecycle || snapshot) {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
        e.legacy_selection_sent = true;
        let e = &st.embeds[&s.embed];
        st.to_child(e, ChildEvent::Message { embed: s.embed, bytes: s.bytes });
        return Ok(Reply::Ok);
    }
    if e.smime_scope.is_some() {
        return Err(Reply::Refused { reason: refusal::MALFORMED });
    }
    if let Some(pick) = &mut e.smime_picker {
        use crate::picker::{Kind, ToChild};
        if pick.opened || fd.is_some() || !matches!(ToChild::decode(&s.bytes),
            Some(ToChild::Open(filter)) if filter.kind == Kind::File && !filter.write && !filter.multiple)
        {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
        pick.opened = true;
    }
    if e.role.name == "picker" && fd.is_none() {
        use crate::picker::{Fill, Kind, ToChild};
        match ToChild::decode(&s.bytes) {
            Some(ToChild::Open(filter)) => {
                if filter.kind == Kind::NewFolder && e.new_folder == NewFolder::No {
                    e.new_folder = NewFolder::Asked;
                }
            }
            // Filling: one step at a time, only while the picker fills.
            Some(ToChild::Fill { id, step }) => match e.new_folder {
                NewFolder::Filling { pending: None } => {
                    e.new_folder = NewFolder::Filling { pending: Some((id, matches!(step, Fill::Part { .. }))) };
                }
                _ => return Err(Reply::Refused { reason: refusal::MALFORMED }),
            },
            Some(ToChild::Finish) => match e.new_folder {
                NewFolder::Filling { pending: None } => e.new_folder = NewFolder::Finished,
                _ => return Err(Reply::Refused { reason: refusal::MALFORMED }),
            },
            _ => {}
        }
    }
    if matches!(e.role.provider, Provider::Pinned(_)) {
        // The first message says what is asked and is the only one a
        // picker takes; a field then takes suggestions and Clear. A picker
        // opens only on the person's press in the parent's window.
        use crate::contacts::ToChild;
        let m = ToChild::decode(&s.bytes).ok_or(Reply::Refused { reason: refusal::MALFORMED })?;
        let fits = match (&e.contact, &m, e.role.name) {
            (None, ToChild::Pick { .. }, "contact-picker") | (None, ToChild::Field { .. }, "contact-field") => true,
            (Some(ToChild::Field { .. }), ToChild::Candidates { .. } | ToChild::Clear, _) => true,
            _ => false,
        };
        if fd.is_some() || !fits {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
        if matches!(m, ToChild::Pick { .. }) {
            let window = e.parent_window;
            if !shared.compositor.lock().unwrap().spend_press(window, catalogue::CONTACT_PRESS_MS) {
                return Err(Reply::Refused { reason: refusal::NO_PRESS });
            }
        }
        let e = st.embeds.get_mut(&s.embed).ok_or(Reply::Refused { reason: refusal::NOT_YOURS })?;
        if e.contact.is_none() {
            e.contact = Some(m);
        }
    }
    let Some(e) = st.embeds.get_mut(&s.embed) else { return Err(Reply::Refused { reason: refusal::NOT_YOURS }) };
    if e.role.name == "web-island" && e.island.is_none() && s.bytes != b"advance" {
        return Err(Reply::Refused { reason: refusal::MALFORMED });
    }
    if fd.is_some() && !e.role.takes_fd {
        return Err(Reply::Refused { reason: refusal::MALFORMED });
    }
    if let Some(f) = fd.as_ref() {
        if e.role.name == "picker" {
            use crate::picker::{Kind, ToChild};
            let save = match ToChild::decode(&s.bytes) {
                Some(ToChild::Open(filter)) => filter.kind == Kind::Save,
                Some(ToChild::Commit(_)) => true,
                _ => false,
            };
            if !save { return Err(Reply::Refused { reason: refusal::MALFORMED }); }
            if !crate::fdpass::sealed(f) {
                return Err(Reply::Refused { reason: refusal::BAD_FD });
            }
        }
        if crate::fdpass::check(f).is_err() || crate::fdpass::narrow(f).is_err() {
            return Err(Reply::Refused { reason: refusal::BAD_FD });
        }
    }
    // A descriptor counts like any message.
    if !e.to_child.take(Instant::now()).0 {
        return Err(Reply::Refused { reason: refusal::RATE });
    }
    if let Some(state) = &mut e.island {
        let accepted = e.bound && state.accepts_control(&s.bytes, e.media_ready);
        if !accepted { return Err(Reply::Refused { reason: refusal::MALFORMED }); }
    }
    let e = &st.embeds[&s.embed];
    match fd {
        Some(fd) => st.to_child_fd(e, ChildEvent::MessageFd { embed: s.embed, bytes: s.bytes }, fd),
        None => st.to_child(e, ChildEvent::Message { embed: s.embed, bytes: s.bytes }),
    }
    Ok(Reply::Ok)
}

/// A child's message for its parent, and on a role that returns one (the
/// picker), a regular file. Every refusal closes the descriptor.
fn emit(shared: &Arc<Shared>, conn: ConnId, m: proto::Emit, fd: Option<OwnedFd>) -> Result<Reply, Reply> {
    let mut st = shared.state.lock().unwrap();
    let Some(e) = st.embeds.get_mut(&m.embed).filter(|e| e.child == conn) else {
        return Err(Reply::Refused { reason: refusal::NOT_YOURS });
    };
    if m.bytes.len() > catalogue::MAX_MESSAGE {
        return Err(Reply::Refused { reason: refusal::TOO_BIG });
    }
    if e.role.name == "smime-legacy-read" {
        if !e.bound || fd.is_some() || !matches!(&m.bytes[..], b"opened" | b"closed" | b"cancelled" | b"enrolled" | b"forgotten") {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
    } else if e.smime_scope.is_some() {
        use crate::smime_provision::Outcome;
        match Outcome::decode(&m.bytes) {
            Some(Outcome::Failed) if !e.attached => {}
            Some(_) if e.bound => {}
            _ => return Err(Reply::Refused { reason: refusal::MALFORMED }),
        }
    }
    if matches!(e.role.provider, Provider::Pinned(_)) {
        // Only an answer to what was asked, once the slot is on screen
        // (the person did it there), and a picker's only once.
        use crate::contacts::ToParent;
        let ok = match (&e.contact, ToParent::decode(&m.bytes)) {
            (Some(asked), Some(answer)) => answer.fits(asked),
            _ => false,
        };
        if !ok || e.contact_done || fd.is_some() {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
        if !e.attached {
            return Err(Reply::Refused { reason: refusal::NOT_ATTACHED });
        }
        e.contact_done = e.role.name == "contact-picker";
    }
    if fd.is_some() && !e.role.returns_fd {
        return Err(Reply::Refused { reason: refusal::MALFORMED });
    }
    // Only once the child's window is in the slot: a pick is something the
    // user did there.
    if fd.is_some() && !e.attached {
        return Err(Reply::Refused { reason: refusal::NOT_ATTACHED });
    }
    let fill = if e.role.name == "picker" {
        use crate::picker::ToParent;
        match ToParent::decode(&m.bytes) {
            // The folder stays the picker's (never a descriptor of it), once.
            Some(ToParent::NewFolder { .. }) => return Err(Reply::Refused { reason: refusal::MALFORMED }),
            Some(ToParent::Filling { .. }) => {
                if e.new_folder != NewFolder::Asked || fd.is_some() {
                    return Err(Reply::Refused { reason: refusal::MALFORMED });
                }
                e.new_folder = NewFolder::Filling { pending: None };
                true
            }
            // Only the answer to the step asked; a part's comes with its
            // empty file, narrowed to writing it.
            Some(ToParent::Filled { id } | ToParent::FillRefused { id, .. }) => {
                let NewFolder::Filling { pending: Some((asked, part)) } = e.new_folder else {
                    return Err(Reply::Refused { reason: refusal::MALFORMED });
                };
                let filled = matches!(ToParent::decode(&m.bytes), Some(ToParent::Filled { .. }));
                if asked != id || fd.is_some() != (filled && part) {
                    return Err(Reply::Refused { reason: refusal::MALFORMED });
                }
                if let Some(f) = fd.as_ref() {
                    if crate::fdpass::check_new_part(f).is_err() || crate::fdpass::narrow_part(f).is_err() {
                        return Err(Reply::Refused { reason: refusal::BAD_FD });
                    }
                }
                e.new_folder = NewFolder::Filling { pending: None };
                true
            }
            _ => false,
        }
    } else {
        false
    };
    if fill {
    } else if let Some(f) = fd.as_ref().filter(|_| e.smime_picker.is_none()) {
        match crate::fdpass::check_returned(f) {
            Ok(w) if crate::fdpass::narrow_returned(f, w).is_ok() => {}
            _ => return Err(Reply::Refused { reason: refusal::BAD_FD }),
        }
    }
    if let Some(pick) = &mut e.smime_picker {
        use crate::picker::ToParent;
        if !e.bound || !pick.opened || pick.finished {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
        match (ToParent::decode(&m.bytes), fd.as_ref()) {
            (Some(ToParent::File { size, write: false, .. }), Some(f)) if !pick.delivered => {
                if !matches!(crate::fdpass::check_returned(f), Ok(false))
                    || !(1..=SMIME_PICK_MAX).contains(&size)
                    || regular_file_size(f) != Some(size)
                    || crate::fdpass::narrow_returned(f, false).is_err()
                {
                    return Err(Reply::Refused { reason: refusal::BAD_FD });
                }
                pick.delivered = true;
            }
            (Some(ToParent::Done { files: 1 }), None) if pick.delivered => pick.finished = true,
            (Some(ToParent::Cancelled | ToParent::Failed { .. }), None) => pick.finished = true,
            _ => return Err(Reply::Refused { reason: refusal::MALFORMED }),
        }
    }
    if e.role.name == "web-island" {
        if e.island.is_some() && !e.bound {
            return Err(Reply::Refused { reason: refusal::NOT_ATTACHED });
        }
        if e.island.is_some() && m.bytes.len() > crate::web_island::MAX_FRAME {
            return Err(Reply::Refused { reason: refusal::TOO_BIG });
        }
        if e.island.is_none() && m.bytes != b"frame" {
            return Err(Reply::Refused { reason: refusal::MALFORMED });
        }
    }
    let (ok, first_drop) = e.to_parent.take(Instant::now());
    if ok {
        if let Some(lifecycle) = &mut e.island {
            match lifecycle.receive(&m.bytes) {
                Some(crate::web_island::Report::MediaReady) => e.media_ready = true,
                Some(_) => {}
                None => return Err(Reply::Refused { reason: refusal::MALFORMED }),
            }
        }
    }
    let e = &st.embeds[&m.embed];
    if !ok {
        if first_drop {
            st.to_parent(e, ParentEvent::Dropped { embed: m.embed });
        }
        return Err(Reply::Refused { reason: refusal::RATE });
    }
    match fd {
        Some(fd) => st.to_parent_fd(e, ParentEvent::MessageFd { embed: m.embed, bytes: m.bytes }, fd),
        None => st.to_parent(e, ParentEvent::Message { embed: m.embed, bytes: m.bytes }),
    }
    Ok(Reply::Ok)
}

fn regular_file_size(fd: &OwnedFd) -> Option<u64> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat initializes stat on success; the fd stays owned by limend.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `fstat` returned 0, so `stat` is fully initialized.
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    u64::try_from(stat.st_size).ok()
}

/// A web island's parent spends the person's press in the island
/// (navigator-islands.md I6.8).
fn spend_press(shared: &Arc<Shared>, conn: ConnId, p: proto::SpendPress) -> Result<Reply, Reply> {
    let st = shared.state.lock().unwrap();
    let Some(e) = st.embeds.get(&p.embed).filter(|e| e.parent == conn) else {
        return Err(Reply::Refused { reason: refusal::NOT_YOURS });
    };
    let child_w = match e.child_window {
        Some(w) if e.island.is_some() && e.bound => w,
        _ => return Err(Reply::Refused { reason: refusal::NO_PRESS }),
    };
    // Not held across frescod's answer: a slow frescod must not stall
    // every other connection. An island gone meanwhile costs one press.
    drop(st);
    // Only a press in the island itself: one on the parent's own chrome
    // is not the page's.
    if shared.compositor.lock().unwrap().spend_press(child_w, catalogue::ISLAND_PRESS_MS) {
        Ok(Reply::Ok)
    } else {
        Err(Reply::Refused { reason: refusal::NO_PRESS })
    }
}

/// Files, for a "Show in Files" ask on one of its picker embeds, spends
/// the press the parent sent with it: frescod checks that the parent's own
/// window minted it, for a button or Enter, and that it is unspent.
fn spend_show(shared: &Arc<Shared>, conn: ConnId, p: proto::ShowPress) -> Result<Reply, Reply> {
    let st = shared.state.lock().unwrap();
    let Some(e) = st.embeds.get(&p.embed).filter(|e| e.child == conn) else {
        return Err(Reply::Refused { reason: refusal::NOT_YOURS });
    };
    if e.role.name != "picker" {
        return Err(Reply::Refused { reason: refusal::NO_PRESS });
    }
    let parent_uid = e.parent_uid;
    // Not held across frescod's answer.
    drop(st);
    let show = fresco_protocol::activation::purpose::SHOW;
    if shared.compositor.lock().unwrap().spend_token(p.press, parent_uid, show) {
        Ok(Reply::Ok)
    } else {
        Err(Reply::Refused { reason: refusal::NO_PRESS })
    }
}

/// The parent's embed's memory use. Only an embed limend spawned has a
/// jail of its own to measure; a system provider's use is not the parent's.
fn usage(shared: &Arc<Shared>, conn: ConnId, u: proto::Usage) -> Result<Reply, Reply> {
    let st = shared.state.lock().unwrap();
    match st.embeds.get(&u.embed) {
        Some(e) if e.parent == conn && e.spawned => {}
        Some(e) if e.parent == conn => return Err(Reply::Refused { reason: refusal::NO_USAGE }),
        _ => return Err(Reply::Refused { reason: refusal::NOT_YOURS }),
    }
    drop(st);
    // Neither lock held across portcullisd's answer, which can take a second.
    let probe = shared.launcher.lock().unwrap().usage(u.embed);
    match probe.and_then(|mut p| p.ask()) {
        Some((memory, cap)) => Ok(Reply::Usage { memory, cap }),
        None => Err(Reply::Refused { reason: refusal::NO_USAGE }),
    }
}

/// The child's PiP request (atrium-player-pip-keys.md §3).
fn pip(shared: &Arc<Shared>, conn: ConnId, p: proto::Pip) -> Result<Reply, Reply> {
    let no = Err(Reply::Refused { reason: refusal::NO_PIP });
    let mut st = shared.state.lock().unwrap();
    let Some(e) = st.embeds.get(&p.embed).filter(|e| e.child == conn) else {
        return Err(Reply::Refused { reason: refusal::NOT_YOURS });
    };
    if !p.on {
        if !e.pip {
            return Ok(Reply::Ok);
        }
        pip_off(shared, &mut st, p.embed);
        return Ok(Reply::Ok);
    }
    if e.pip {
        return Ok(Reply::Ok);
    }
    // Only a shown player: bound into a visible slot.
    if !catalogue::PIP_ROLES.contains(&e.role.name) || !e.bound || p.aspect.contains(&0) || p.aspect.iter().any(|&v| v > 100_000) {
        return no;
    }
    let (parent_w, child_w) = (e.parent_window, e.child_window.expect("bound"));
    {
        let mut comp = shared.compositor.lock().unwrap();
        // A real press, routed by frescod, on the player or its page.
        if !comp.pressed_within(child_w, catalogue::PIP_GESTURE_MS) && !comp.pressed_within(parent_w, catalogue::PIP_GESTURE_MS) {
            return no;
        }
    }
    // One PiP at a time: the new one replaces the last.
    let last: Vec<EmbedId> = st.embeds.iter().filter(|(_, e)| e.pip).map(|(k, _)| *k).collect();
    for k in last {
        pip_off(shared, &mut st, k);
    }
    // Released with keep_shown, frescod tells forum-wm it is a PiP window
    // (WmRole::Pip), and forum-wm puts it in the pip layer.
    if let Err(r) = shared.compositor.lock().unwrap().release(parent_w, child_w) {
        eprintln!("limend: embed {}: frescod would not release the slot for PiP ({r})", p.embed);
        return no;
    }
    let e = st.embeds.get_mut(&p.embed).unwrap();
    e.pip = true;
    e.bound = false;
    let e = &st.embeds[&p.embed];
    st.to_parent(e, ParentEvent::Pip { embed: p.embed, on: true });
    st.to_child(e, ChildEvent::Pip { embed: p.embed, on: true });
    Ok(Reply::Ok)
}

/// Out of PiP: Forum drops the window, and it goes back into its slot as
/// the parent last placed it, or is suspended if the slot is hidden now.
fn pip_off(shared: &Arc<Shared>, st: &mut State, embed: EmbedId) {
    let Some(e) = st.embeds.get_mut(&embed) else { return };
    e.pip = false;
    // Bound into its slot again (below), it is no longer frescod's PiP
    // window, and forum-wm drops it from the pip layer.
    let e = &st.embeds[&embed];
    st.to_parent(e, ParentEvent::Pip { embed, on: false });
    st.to_child(e, ChildEvent::Pip { embed, on: false });
    let shown = e.visible && e.rect.is_some();
    if shown {
        rebind_quiet(shared, st, embed);
    } else {
        st.to_parent(e, ParentEvent::Suspended { embed });
        st.to_child(e, ChildEvent::Suspended { embed });
    }
}

/// `rebind`, without the `Resumed` a return to the slot would otherwise
/// send (the `Pip` event said it).
fn rebind_quiet(shared: &Arc<Shared>, st: &mut State, embed: EmbedId) {
    if let Some(e) = st.embeds.get_mut(&embed) {
        e.bound = true;
    }
    // Bound already as far as rebind knows, so it binds without telling.
    let Some(e) = st.embeds.get(&embed) else { return };
    let (Some(rect), Some(child)) = (e.rect, e.child_window) else { return };
    let r = shared.compositor.lock().unwrap().bind(e.parent_window, child, e.slot_kind(), Some(rect), e.z);
    if !matches!(r, Ok((pu, cu)) if pu == e.parent_uid && cu == e.child_uid) {
        eprintln!("limend: embed {embed}: rebinding after PiP failed ({r:?})");
        if let Some(e) = st.embeds.get_mut(&embed) {
            e.bound = false;
        }
    }
}

/// The share sheet's `CHOOSE` (share-sheet.md §3): only the `share`
/// provider, only for an embed it serves, only an app that is a target for
/// the parent's person. The choice is the parent's, for one request.
fn choose(shared: &Arc<Shared>, conn: ConnId, c: proto::Choose) -> Result<Reply, Reply> {
    let (parent, parent_uid) = {
        let st = shared.state.lock().unwrap();
        match st.embeds.get(&c.embed) {
            Some(e) if e.child == conn && e.role.name == "share" && !e.spawned => (e.parent, e.parent_uid),
            _ => return Err(Reply::Refused { reason: refusal::NOT_YOURS }),
        }
    };
    let person = (shared.resolve)(parent_uid).map(|(u, _)| u).unwrap_or_default();
    let ok = crate::manifests::plausible_id(&c.app)
        && c.persona.as_deref().is_none_or(plausible_persona)
        && shared.target_check.lock().unwrap().as_ref().is_none_or(|check| check(&person, &c.app));
    if !ok {
        eprintln!("limend: the share sheet chose {:?}, not a share target for {person}", c.app);
        return Err(Reply::Refused { reason: refusal::NOT_A_TARGET });
    }
    let mut st = shared.state.lock().unwrap();
    // The parent may have gone meanwhile; a choice for nobody is dropped.
    if st.embeds.get(&c.embed).is_some_and(|e| e.parent == parent) {
        st.choices.insert(parent, (c.app, c.persona, Instant::now()));
    }
    Ok(Reply::Ok)
}

/// A persona's name as policy.toml has them ("personal", "work",
/// "side-project"). Whether it is one of the person's, and whether the
/// crossing is on, is portcullisd's to say.
fn plausible_persona(p: &str) -> bool {
    !p.is_empty() && p.len() <= 32 && p.starts_with(|c: char| c.is_ascii_lowercase())
        && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn provide(shared: &Arc<Shared>, conn: ConnId, uid: u32, p: proto::Provide) -> Result<Reply, Reply> {
    let role = catalogue::role(&p.role).ok_or(Reply::Refused { reason: refusal::UNKNOWN_ROLE })?;
    let Provider::System(app) = role.provider else { return Err(Reply::Refused { reason: refusal::NOT_PROVIDER }) };
    // Only the catalogue's own service: by its fixed system uid when one is
    // configured, otherwise by its registry identity.
    let fixed = shared.system_uids.lock().unwrap().get(app).copied();
    let ok = match fixed {
        None if matches!(role.name, "smime-provision" | "smime-legacy-read") => false,
        Some(u) => u == uid,
        None => matches!((shared.resolve)(uid), Some((_, a)) if a == app),
    };
    if !ok {
        return Err(Reply::Refused { reason: refusal::NOT_PROVIDER });
    }
    if role.name == "mail-sign-in" {
        let Some((owner, _)) = (shared.resolve)(uid) else { return Err(Reply::Refused { reason: refusal::NOT_PROVIDER }); };
        if !shared.mail_sheet_provider.lock().unwrap().as_ref().is_some_and(|f| f(uid)) {
            return Err(Reply::Refused { reason: refusal::NOT_PROVIDER });
        }
        let persona = shared.persona.lock().unwrap().as_ref().and_then(|f| f(uid));
        shared.state.lock().unwrap().mail_sheets.insert((owner, persona), (conn, uid));
    } else {
        shared.state.lock().unwrap().providers.insert(role.name, (conn, uid));
    }
    Ok(Reply::Ok)
}

/// Take `e` (already removed) down: release the slot, tell the child, end
/// a spawned child's jail after the grace period.
fn end(shared: &Arc<Shared>, st: &mut State, embed: EmbedId, e: Embed, tell_parent: bool) {
    if e.smime_scope.is_some() {
        end_smime_picker(shared, st, embed);
    }
    // PiP doesn't outlive the embed: the child's window goes with it.
    if e.bound {
        if let Some(c) = e.child_window {
            let _ = shared.compositor.lock().unwrap().bind(e.parent_window, c, e.slot_kind(), None, e.z);
        }
    }
    st.to_child(&e, ChildEvent::Detaching { embed });
    if let Some(t) = e.audio_ticket {
        // Off the state lock, like the issue: a stalled choragusd must not
        // hold every other embed's traffic.
        let sh = shared.clone();
        std::thread::spawn(move || {
            if let Some(a) = sh.attribution.lock().unwrap().as_mut() {
                a.cancel(t);
            }
        });
    }
    if tell_parent {
        st.to_parent(&e, ParentEvent::Detached { embed });
    }
    if e.spawned {
        let sh = shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(catalogue::DETACH_GRACE_MS));
            sh.launcher.lock().unwrap().end(embed);
        });
    }
}

fn end_smime_picker(shared: &Arc<Shared>, st: &mut State, sheet: EmbedId) {
    let pick = st.embeds.iter().find_map(|(id, e)| {
        e.smime_picker.as_ref().is_some_and(|pick| pick.sheet == sheet).then_some(*id)
    });
    if let Some(id) = pick {
        let e = st.embeds.remove(&id).expect("picker is still registered");
        end(shared, st, id, e, true);
    }
}

/// A connection closed: its embeds end, as parent or as child.
fn gone(shared: &Arc<Shared>, conn: ConnId) {
    let mut st = shared.state.lock().unwrap();
    st.conns.remove(&conn);
    st.providers.retain(|_, (c, _)| *c != conn);
    st.mail_sheets.retain(|_, (c, _)| *c != conn);
    st.choices.remove(&conn);
    let mine: Vec<EmbedId> = st.embeds.iter().filter(|(_, e)| e.parent == conn || e.child == conn).map(|(k, _)| *k).collect();
    for id in mine {
        let Some(e) = st.embeds.remove(&id) else { continue };
        if e.child == conn {
            st.to_parent(&e, ParentEvent::ChildLost { embed: id });
        }
        end(shared, &mut st, id, e, false);
    }
}
