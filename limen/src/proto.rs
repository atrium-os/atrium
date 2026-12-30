//! limend's wire: CLASS_LIMEN, postcard payloads (limen.md §11).
//!
//! A parent's requests get a [`Reply`] (IS_RESPONSE, same op). Events go
//! out as ASYNC_EVENT: [`ParentEvent`] to a parent, [`ChildEvent`] to a
//! child or a system provider. A provider serves many instances on one
//! connection, so every child op names its embed.

use serde::{Deserialize, Serialize};

pub use crate::catalogue::SlotKind;

pub const CLASS: u8 = aqueduct::classes::CLASS_LIMEN;

pub mod op {
    // parent
    pub const REQUEST: u16 = 0x01;
    pub const PLACE: u16 = 0x02;
    pub const SEND: u16 = 0x03;
    pub const DETACH: u16 = 0x04;
    pub const SET_VISIBLE: u16 = 0x05;
    /// [`Send`](super::Send) with one descriptor in the same frame, for a
    /// role that takes one (catalogue `takes_fd`).
    pub const SEND_FD: u16 = 0x06;
    /// Signed Navigator requests its fixed engine with a fresh fetch channel.
    pub const REQUEST_ISLAND: u16 = 0x07;
    /// Irreversibly restrict this fresh connection before handing it to Navigator UI.
    pub const DELEGATE_NAVIGATOR_UI: u16 = 0x08;
    /// Trusted Arca UI only: `(provisioning sheet, its window token)`.
    pub const REQUEST_SMIME_PICKER: u16 = 0x09;
    /// Signed Navigator requests its engine for a whole live page: as
    /// [`REQUEST_ISLAND`], with the engine manifest's memory limit rather
    /// than a part's (navigator-islands.md I6.6).
    pub const REQUEST_PAGE_ISLAND: u16 = 0x0a;
    /// Curia only: [`AppSettings`], an app's own settings pane in the
    /// persona Curia names (curia.md §15).
    pub const REQUEST_APP_SETTINGS: u16 = 0x0b;
    /// [`Plugin`]: one of the parent's plugins (`editor-extension`,
    /// dev-tools.md §3.8), the app it names.
    pub const REQUEST_PLUGIN: u16 = 0x0c;
    /// The parent's person's installed plugins: [`Reply::Plugins`].
    pub const LIST_PLUGINS: u16 = 0x0e;
    /// [`SpendPress`]: did the person press in this web island lately?
    /// Spends that press (navigator-islands.md I6.8).
    pub const SPEND_PRESS: u16 = 0x0d;
    /// [`Usage`]: how much memory one of the parent's spawned embeds uses
    /// now, [`Reply::Usage`] (navigator-ui.md §15.3).
    pub const USAGE: u16 = 0x0f;
    /// `(window, z)`: the Ludus scene worker for a game's window, with a
    /// fresh private scene channel ([`ParentEvent::SceneWire`]). The role
    /// `scene` is refused on a plain [`REQUEST`]: it is nothing without
    /// its channel.
    pub const REQUEST_SCENE: u16 = 0x1f;
    /// [`REQUEST_SCENE`], with the scene right below the window instead of
    /// above it: the game draws its menus and text over its own scene, and
    /// leaves the rest of its window transparent (limen.md §5.1). No other
    /// role can be asked for so.
    pub const REQUEST_SCENE_UNDER: u16 = 0x1e;
    // child or system provider
    pub const PROVIDE: u16 = 0x10;
    pub const READY: u16 = 0x11;
    pub const EMIT: u16 = 0x12;
    pub const FOCUS_OUT: u16 = 0x13;
    /// [`Pip`](super::Pip): the child's window into or out of
    /// picture-in-picture.
    pub const PIP: u16 = 0x14;
    /// [`Emit`](super::Emit) with one descriptor in the same frame, for a
    /// role that returns one (catalogue `returns_fd`: the picker's file).
    pub const EMIT_FD: u16 = 0x15;
    /// [`Choose`](super::Choose): the share sheet names the app the person
    /// chose for its parent's next `share-target`.
    pub const CHOOSE: u16 = 0x16;
    /// [`ShowPress`](super::ShowPress): Files spends the press that came
    /// with a "Show in Files" ask (scrinium.md §4.5).
    pub const SPEND_SHOW: u16 = 0x17;
    /// [`FocusIn`](super::FocusIn): Tab in the parent reached this slot.
    pub const FOCUS_IN: u16 = 0x18;
    // events
    pub const EV_PARENT: u16 = 0x80;
    pub const EV_CHILD: u16 = 0x81;
}

pub mod refusal {
    pub const UNKNOWN_ROLE: u8 = 1;
    pub const NO_PROVIDER: u8 = 2;
    pub const NOT_YOUR_WINDOW: u8 = 3;
    pub const TOO_MANY: u8 = 4;
    pub const NOT_YOURS: u8 = 5;
    pub const TOO_BIG: u8 = 6;
    pub const MALFORMED: u8 = 7;
    pub const NOT_PROVIDER: u8 = 8;
    pub const LAUNCH_FAILED: u8 = 9;
    pub const NOT_ATTACHED: u8 = 10;
    pub const NOT_AN_APP: u8 = 11;
    pub const RATE: u8 = 12;
    /// The descriptor isn't a read-only regular file or pipe.
    pub const BAD_FD: u8 = 13;
    /// PiP: not this role, no recent press, not shown, or Forum said no.
    pub const NO_PIP: u8 = 14;
    /// The parent's manifest doesn't name this role in `embeds`
    /// (app-composition.md §5.1).
    pub const NOT_EMBEDDABLE: u8 = 15;
    /// `CHOOSE`: the app doesn't implement `share-target` for the parent's
    /// person.
    pub const NOT_A_TARGET: u8 = 16;
    /// `REQUEST_APP_SETTINGS`: the parent isn't Curia, or the app doesn't
    /// implement `app-settings` for the parent's person.
    pub const NO_PANE: u8 = 17;
    /// `REQUEST_PLUGIN`: the app doesn't implement `editor-extension` for
    /// the parent's person.
    pub const NO_PLUGIN: u8 = 18;
    /// `SPEND_PRESS`: no unspent press routed to the island's window within
    /// `catalogue::ISLAND_PRESS_MS`, or the embed isn't a bound web island.
    pub const NO_PRESS: u8 = 19;
    /// `USAGE`: the embed's jail can't say (a system provider, no racct,
    /// or portcullisd didn't answer in time).
    pub const NO_USAGE: u8 = 20;
}

pub type EmbedId = u64;

/// frescod's embed token for a window (EV_WINDOW_EMBED_TOKEN): 16 random
/// bytes pushed only to the window's owner, so holding one proves the
/// window. App window ids are not global in split mode; tokens are.
pub type WindowToken = [u8; 16];

/// Embed a `role` child into the caller's window named by `window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub role: String,
    pub window: WindowToken,
    /// Stacking among the parent window's slots: higher above lower (a
    /// document's video above the doc-viewer). Credential slots are above
    /// every plain one whatever this says.
    pub z: u8,
}

/// Curia asks for `app`'s settings pane (`app-settings`) in `persona` of
/// its person ("personal" or a named one), into its window `window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    pub window: WindowToken,
    pub z: u8,
    pub app: String,
    pub persona: String,
}

/// A plugin, `app`, for the parent's window `window` (its panel, if it
/// shows one, goes in a slot there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plugin {
    pub window: WindowToken,
    pub z: u8,
    pub app: String,
    /// A workspace the parent has picked whose `work` the plugin may read
    /// at `/work` (`workspace-read`, granted by the person there):
    /// portcullisd mounts it only if the parent picked it and the plugin's
    /// manifest asks.
    pub workspace: Option<String>,
}

/// The slot's rect in the parent window's surface pixels; `None` hides it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place { pub embed: EmbedId, pub rect: Option<[f32; 4]> }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Send { pub embed: EmbedId, pub bytes: Vec<u8> }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detach { pub embed: EmbedId }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetVisible { pub embed: EmbedId, pub visible: bool }

/// A system service offers `role` (it must be the catalogue's provider).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provide { pub role: String }

/// The child's window for `embed` is open; `window` is its embed token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ready { pub embed: EmbedId, pub window: WindowToken }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emit { pub embed: EmbedId, pub bytes: Vec<u8> }

/// Tab left the child's focus order: the parent focuses its next widget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusOut { pub embed: EmbedId, pub forward: bool }

/// Tab in the parent reached the slot (the parent gave its child the keys
/// with frescod's `OP_WINDOW_FOCUS_EMBED_AT`): the child focuses its first
/// widget, or its last with `forward` false. Moves focus only; grants
/// nothing (no press).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusIn { pub embed: EmbedId, pub forward: bool }

/// The child asks for picture-in-picture (`on`), or to go back into its
/// slot. `aspect` is its video's width:height, for Forum's sizing; going
/// in needs a press on the child's or the parent's window within
/// `catalogue::PIP_GESTURE_MS` (frescod routed it, so no one can fake it).
/// One embed is in PiP at a time: a new one ends the last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pip { pub embed: EmbedId, pub on: bool, pub aspect: [u32; 2] }

/// The parent of a web island asks whether a real press, routed by
/// frescod, reached the island's window within
/// `catalogue::ISLAND_PRESS_MS` and was not spent yet; `Ok` spends it. The
/// engine's own word that the person pressed is not proof: this is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendPress { pub embed: EmbedId }

/// Files, the picker, spends `press`, which the parent of its embed
/// `embed` sent with `picker::ToChild::Show`: `Ok`, or `NO_PRESS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShowPress { pub embed: EmbedId, pub press: [u8; 16] }

/// The parent asks how much memory its embed's jail uses now. Only for an
/// embed limend started; at most one answer a second per embed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage { pub embed: EmbedId }

/// From the share sheet, for one of its `share` embeds: the person chose
/// `app` (a registry app id). The parent's next `share-target` request,
/// within `catalogue::CHOICE_MS`, starts that app; nothing else can.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choose {
    pub embed: EmbedId,
    pub app: String,
    /// Another of the person's personas to start `app` in (share-sheet.md
    /// §7: "personal" or a named one); `None` is the parent's own. Only
    /// while the person's `share` crossing switch is on, which portcullisd
    /// checks when it starts the target.
    #[serde(default)]
    pub persona: Option<String>,
}

/// An installed plugin, from its manifest (`[app] name`,
/// `[roles.editor-extension]`, `[capabilities] network`), checked by
/// portcullisd at install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub app: String,
    pub name: String,
    pub languages: Vec<String>,
    pub commands: Vec<String>,
    pub panel: Option<String>,
    pub workspace_read: bool,
    /// Where it may connect: empty for nowhere, `loopback`, `anywhere`,
    /// or its destinations (`host[:port]`).
    pub network: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Ok,
    Embed { embed: EmbedId },
    Refused { reason: u8 },
    /// `LIST_PLUGINS`: at most [`crate::catalogue::MAX_PLUGINS`].
    Plugins { plugins: Vec<PluginInfo> },
    /// `USAGE`: resident bytes, and the smallest memory cap on the jail.
    Usage { memory: u64, cap: Option<u64> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParentEvent {
    /// The child's window is bound into the slot.
    Attached { embed: EmbedId },
    Message { embed: EmbedId, bytes: Vec<u8> },
    Suspended { embed: EmbedId },
    Resumed { embed: EmbedId },
    /// The child crashed or exited; the slot is gone.
    ChildLost { embed: EmbedId },
    Detached { embed: EmbedId },
    FocusOut { embed: EmbedId, forward: bool },
    /// The child went over the message rate; told once.
    Dropped { embed: EmbedId },
    /// The child's window went into picture-in-picture (`on`: draw a
    /// placeholder in the slot) or came back. From limend, so the parent
    /// can trust it. No `Suspended` comes while in PiP.
    Pip { embed: EmbedId, on: bool },
    /// A message with one descriptor (a role that returns one: the
    /// picker's file), a regular file narrowed by limend to what its open
    /// mode allows: take it with
    /// [`Parent::take_fd`](crate::client::Parent::take_fd).
    MessageFd { embed: EmbedId, bytes: Vec<u8> },
    /// Limen's freshly paired endpoint for answering this worker's fetches.
    /// Take the socket with Parent::take_island_fetch.
    IslandFetch { embed: EmbedId },
    IslandStopped { embed: EmbedId },
    /// The parent's end of the private scene channel limend paired for a
    /// `scene` embed; the worker holds the other. Take the socket with
    /// [`Parent::take_scene_wire`](crate::client::Parent::take_scene_wire).
    /// Added at the end of the enum.
    SceneWire { embed: EmbedId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildEvent {
    /// A new instance. `parent_app` is the parent's registry app id and
    /// `parent_uid` the uid limend read off the parent's connection
    /// (getpeereid; frescod's bind confirms it owns the slot's window), so
    /// a provider such as Arca can look the publisher up in the launch
    /// registry itself. Data, never authority.
    Attach { embed: EmbedId, role: String, parent_app: String, parent_uid: u32 },
    Message { embed: EmbedId, bytes: Vec<u8> },
    /// A message with one descriptor, read-only and narrowed by limend:
    /// take it with [`Child::take_fd`](crate::client::Child::take_fd).
    MessageFd { embed: EmbedId, bytes: Vec<u8> },
    Suspended { embed: EmbedId },
    Resumed { embed: EmbedId },
    /// The parent is gone or detached it: stop, the jail ends shortly.
    Detaching { embed: EmbedId },
    /// Right after `Attach`, for a role that plays sound (`media-player`):
    /// choragusd's attribution ticket. The child puts it in its Lyra `Hello`
    /// and its streams count as the parent's; there is none when the parent
    /// doesn't hold `audio` (lyra-v1.md §4). It dies with the embed.
    AudioTicket { embed: EmbedId, ticket: [u8; 16] },
    /// PiP began or ended (also when another embed's PiP replaced this one).
    Pip { embed: EmbedId, on: bool },
    /// Right after `Attach`, for a role that keeps personas apart
    /// ([`crate::catalogue::PERSONA_ROLES`], the picker): the persona the
    /// parent runs in, from the launch registry by its uid (`None`:
    /// Personal). Personas.md §4.1: a Work app's picker shows Work's
    /// folders. Added 2026-11-18 at the end of the enum.
    ParentPersona { embed: EmbedId, persona: Option<String> },
    /// Tab in the parent reached this slot: focus the first widget, or the
    /// last with `forward` false ([`FocusIn`]). Added at the end of the enum.
    FocusIn { embed: EmbedId, forward: bool },
}
