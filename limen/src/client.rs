//! The two ends of an embed, as apps use them (limen.md §11).
//!
//! Both are synchronous: a request waits for its reply, and events that
//! arrive meanwhile are queued for [`Parent::poll`] / [`Child::poll`].

use std::collections::VecDeque;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use aqueduct::{flag, Connection};
use serde::Serialize;

use crate::proto::{self, op, ChildEvent, EmbedId, ParentEvent, Reply, WindowToken};

/// In a directory of its own, so a capability can mount it into a jail
/// (navigator-ui.md §2.3a); limend links [`OLD_SOCKET`] to it.
pub const DEFAULT_SOCKET: &str = "/atrium/sockets/limen/limend.sock";
/// limend's old place: a link to [`DEFAULT_SOCKET`] while clients move.
pub const OLD_SOCKET: &str = "/var/run/atrium/limend.sock";

#[derive(Debug)]
pub enum Error {
    Refused(u8),
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self { Error::Io(e) }
}

struct Wire<E> {
    conn: Connection,
    queued: VecDeque<E>,
    ev_op: u16,
}

impl<E: for<'a> serde::Deserialize<'a>> Wire<E> {
    fn call<T: Serialize>(&mut self, opc: u16, req: &T) -> Result<Reply, Error> {
        self.call_fds(opc, req, &[])
    }

    /// With `fds` in the same frame as the request.
    fn call_fds<T: Serialize>(&mut self, opc: u16, req: &T, fds: &[std::os::fd::RawFd]) -> Result<Reply, Error> {
        let payload = postcard::to_stdvec(req).expect("encodes");
        self.conn.send_message_with_fds(proto::CLASS, opc, flag::RESPONSE_EXPECTED, &payload, fds)?;
        loop {
            let m = self.conn.recv_message_or_timeout(Duration::from_secs(5))?
                .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "limend did not answer"))?;
            if m.opcode_class != proto::CLASS {
                continue;
            }
            if m.flags & flag::IS_RESPONSE != 0 && m.op == opc {
                return postcard::from_bytes(&m.payload)
                    .map_err(|e| Error::Io(io::Error::new(io::ErrorKind::InvalidData, e)));
            }
            if m.op == self.ev_op {
                if let Ok(ev) = postcard::from_bytes(&m.payload) {
                    self.queued.push_back(ev);
                }
            }
        }
    }

    fn ok<T: Serialize>(&mut self, opc: u16, req: &T) -> Result<(), Error> {
        match self.call(opc, req)? {
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Ok(()),
        }
    }

    fn poll(&mut self, wait: Duration) -> Result<Option<E>, Error> {
        if let Some(e) = self.queued.pop_front() {
            return Ok(Some(e));
        }
        // A zero wait means "only what is there": a socket refuses a zero
        // read timeout (EINVAL), which callers took for a lost limend.
        let wait = wait.max(Duration::from_micros(1));
        loop {
            let Some(m) = self.conn.recv_message_or_timeout(wait)? else { return Ok(None) };
            if m.opcode_class == proto::CLASS && m.op == self.ev_op {
                if let Ok(ev) = postcard::from_bytes(&m.payload) {
                    return Ok(Some(ev));
                }
            }
        }
    }
}

/// Open a fresh channel and restrict it before passing it to Navigator UI.
/// An older daemon that does not acknowledge the restriction fails closed.
pub fn navigator_ui_channel(path: impl AsRef<Path>) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    let mut parent = Parent::wrap(Connection::wrap(stream.try_clone()?)?);
    match parent.0.call(op::DELEGATE_NAVIGATOR_UI, &()) {
        Ok(Reply::Ok) => Ok(stream),
        other => Err(io::Error::other(format!("Limen UI channel restriction: {other:?}"))),
    }
}

/// The parent's end: one connection to limend for all of a window's embeds.
pub struct Parent(Wire<ParentEvent>, VecDeque<std::os::fd::OwnedFd>, Option<(EmbedId, UnixStream)>);

impl Parent {
    /// `LIMEN_SOCKET`, else [`DEFAULT_SOCKET`].
    pub fn connect() -> Result<Self, Error> {
        let p = std::env::var("LIMEN_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.into());
        Self::at(p)
    }

    pub fn at(path: impl AsRef<Path>) -> Result<Self, Error> {
        Ok(Self::wrap(Connection::connect(path)?))
    }

    pub fn wrap(conn: Connection) -> Self {
        Parent(Wire { conn, queued: VecDeque::new(), ev_op: op::EV_PARENT }, VecDeque::new(), None)
    }

    /// Ask for a `role` embed in the window `window` names (its frescod
    /// embed token).
    pub fn request(&mut self, role: &str, window: WindowToken) -> Result<EmbedId, Error> {
        self.request_at(role, window, 0)
    }

    /// [`Self::request`] at stacking `z` among the window's slots.
    pub fn request_at(&mut self, role: &str, window: WindowToken, z: u8) -> Result<EmbedId, Error> {
        match self.0.call(op::REQUEST, &proto::Request { role: role.into(), window, z })? {
            Reply::Embed { embed } => Ok(embed),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// Request the fixed Navigator engine. IslandFetch supplies the broker
    /// endpoint of this embed's transport before any child messages.
    pub fn request_island(&mut self, window: WindowToken, z: u8) -> Result<EmbedId, Error> {
        self.island(op::REQUEST_ISLAND, window, z)
    }

    /// [`Parent::request_island`] for a whole live page, which gets the
    /// engine manifest's memory limit rather than a part's.
    pub fn request_page_island(&mut self, window: WindowToken, z: u8) -> Result<EmbedId, Error> {
        self.island(op::REQUEST_PAGE_ISLAND, window, z)
    }

    /// The Ludus scene worker for `window` (ludus.md §9): the next
    /// [`ParentEvent::SceneWire`] for the embed carries this end of the
    /// private scene channel, claimed with [`Parent::take_scene_wire`].
    pub fn request_scene(&mut self, window: WindowToken, z: u8) -> Result<EmbedId, Error> {
        self.island(op::REQUEST_SCENE, window, z)
    }

    /// [`Parent::request_scene`], with the scene right below the window:
    /// it shows where the window is transparent.
    pub fn request_scene_under(&mut self, window: WindowToken, z: u8) -> Result<EmbedId, Error> {
        self.island(op::REQUEST_SCENE_UNDER, window, z)
    }

    fn island(&mut self, opc: u16, window: WindowToken, z: u8) -> Result<EmbedId, Error> {
        match self.0.call(opc, &(window, z))? {
            Reply::Embed { embed } => Ok(embed),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// Settings only: `app`'s own settings pane in `persona` of the
    /// person ("personal" or a named one), into `window` (curia.md §15).
    pub fn request_app_settings(&mut self, window: WindowToken, app: &str, persona: &str) -> Result<EmbedId, Error> {
        let req = proto::AppSettings { window, z: 0, app: app.into(), persona: persona.into() };
        match self.0.call(op::REQUEST_APP_SETTINGS, &req)? {
            Reply::Embed { embed } => Ok(embed),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// One of the parent's plugins: `app`, which must implement
    /// `editor-extension` for the parent's person (dev-tools.md §3.8).
    pub fn request_plugin(&mut self, window: WindowToken, app: &str) -> Result<EmbedId, Error> {
        self.request_plugin_reading(window, app, None)
    }

    /// [`Self::request_plugin`], with `workspace`'s `work` read-only at
    /// `/work` in the plugin's jail (the person granted it there).
    pub fn request_plugin_reading(&mut self, window: WindowToken, app: &str, workspace: Option<&str>) -> Result<EmbedId, Error> {
        let req = proto::Plugin { window, z: 0, app: app.into(), workspace: workspace.map(str::to_string) };
        match self.0.call(op::REQUEST_PLUGIN, &req)? {
            Reply::Embed { embed } => Ok(embed),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// The plugins installed for the parent's person (dev-tools.md §3.8):
    /// only for a parent whose manifest embeds `editor-extension`.
    pub fn list_plugins(&mut self) -> Result<Vec<proto::PluginInfo>, Error> {
        match self.0.call(op::LIST_PLUGINS, &())? {
            Reply::Plugins { plugins } => Ok(plugins),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// Start a read-only picker nested in Arca's bound provisioning sheet.
    /// The file is returned on this connection, owned by Arca.
    pub fn request_smime_picker(&mut self, sheet: EmbedId, window: WindowToken) -> Result<EmbedId, Error> {
        match self.0.call(op::REQUEST_SMIME_PICKER, &(sheet, window))? {
            Reply::Embed { embed } => Ok(embed),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// Where the slot is, in the parent window's surface px; `None` hides it.
    pub fn place(&mut self, embed: EmbedId, rect: Option<[f32; 4]>) -> Result<(), Error> {
        self.0.ok(op::PLACE, &proto::Place { embed, rect })
    }

    pub fn set_visible(&mut self, embed: EmbedId, visible: bool) -> Result<(), Error> {
        self.0.ok(op::SET_VISIBLE, &proto::SetVisible { embed, visible })
    }

    /// Spend the person's press in a web island of ours: `Ok` when frescod
    /// routed one to the island's window within
    /// [`ISLAND_PRESS_MS`](crate::catalogue::ISLAND_PRESS_MS) that wasn't
    /// spent yet; refused with `NO_PRESS` otherwise.
    pub fn spend_press(&mut self, embed: EmbedId) -> Result<(), Error> {
        self.0.ok(op::SPEND_PRESS, &proto::SpendPress { embed })
    }

    /// Tab reached the slot of `embed`: its child focuses its first widget
    /// (its last with `forward` false). Give it the keys with frescod's
    /// `window_focus_embed_at` too.
    pub fn focus_in(&mut self, embed: EmbedId, forward: bool) -> Result<(), Error> {
        self.0.ok(op::FOCUS_IN, &proto::FocusIn { embed, forward })
    }

    /// How much memory our embed's jail uses now: (resident bytes, the
    /// smallest cap on it). Only for an embed limend started; refused with
    /// `NO_USAGE` when its jail can't say.
    pub fn usage(&mut self, embed: EmbedId) -> Result<(u64, Option<u64>), Error> {
        match self.0.call(op::USAGE, &proto::Usage { embed })? {
            Reply::Usage { memory, cap } => Ok((memory, cap)),
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Err(Error::Refused(proto::refusal::MALFORMED)),
        }
    }

    /// A role message, already encoded with the role's types.
    pub fn send(&mut self, embed: EmbedId, bytes: Vec<u8>) -> Result<(), Error> {
        self.0.ok(op::SEND, &proto::Send { embed, bytes })
    }

    /// A role message with one descriptor, for a role that takes one
    /// (`media-player`'s `Load`): a regular file or a pipe, open read-only.
    /// limend checks it, narrows it to read, seek and fstat, and refuses
    /// anything else with `BAD_FD`. The caller keeps its own descriptor.
    pub fn send_fd(&mut self, embed: EmbedId, bytes: Vec<u8>, fd: std::os::fd::BorrowedFd<'_>) -> Result<(), Error> {
        use std::os::fd::AsRawFd;
        match self.0.call_fds(op::SEND_FD, &proto::Send { embed, bytes }, &[fd.as_raw_fd()])? {
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Ok(()),
        }
    }

    pub fn detach(&mut self, embed: EmbedId) -> Result<(), Error> {
        self.0.ok(op::DETACH, &proto::Detach { embed })
    }

    pub fn poll(&mut self, wait: Duration) -> Result<Option<ParentEvent>, Error> {
        let ev = self.0.poll(wait)?;
        self.2 = None;
        if let Some(ParentEvent::IslandFetch { embed } | ParentEvent::SceneWire { embed }) = ev {
            let fd = self.0.conn.take_fds(1).and_then(|mut fds| fds.pop())
                .ok_or_else(|| io::Error::other("missing private channel"))?;
            self.2 = Some((embed, UnixStream::from(fd)));
        }
        if matches!(ev, Some(ParentEvent::MessageFd { .. })) {
            if let Some(fd) = self.0.conn.take_fds(1).and_then(|mut v| v.pop()) {
                self.1.push_back(fd);
            }
        }
        Ok(ev)
    }

    /// Claim only the transport announced by the latest IslandFetch event.
    pub fn take_island_fetch(&mut self, embed: EmbedId) -> Option<UnixStream> {
        self.2.take_if(|(id, _)| *id == embed).map(|(_, socket)| socket)
    }

    /// Claim only the scene channel announced by the latest SceneWire event.
    pub fn take_scene_wire(&mut self, embed: EmbedId) -> Option<UnixStream> {
        self.2.take_if(|(id, _)| *id == embed).map(|(_, socket)| socket)
    }

    /// The descriptor of the last [`ParentEvent::MessageFd`] polled (a
    /// picked file).
    pub fn take_fd(&mut self) -> Option<std::os::fd::OwnedFd> {
        self.1.pop_front()
    }
}

/// The child's end, or a system provider's (which serves many embeds on
/// one connection; every call names its embed).
pub struct Child(Wire<ChildEvent>, VecDeque<std::os::fd::OwnedFd>);

fn parse_limen_fd(val: Option<&str>) -> io::Result<i32> {
    match val {
        None | Some("") => Ok(0),
        Some(s) => s
            .parse::<i32>()
            .ok()
            .filter(|&fd| fd >= 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid LIMEN_FD")),
    }
}

fn limen_fd() -> io::Result<i32> {
    match std::env::var("LIMEN_FD") {
        Ok(v) => parse_limen_fd(Some(v.as_str())),
        Err(std::env::VarError::NotPresent) => Ok(0),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 LIMEN_FD"))
        }
    }
}

impl Child {
    /// A child limend started through portcullisd: its channel is its stdin
    /// (limen.md §4; `LIMEN_FD` names another descriptor, for development).
    /// Returns the child's end and its frescod connection, which is
    /// embed-only (fresco-video.md §8 S1): speak the ordinary fresco client
    /// protocol on it; every window it opens shows only in its slot. Call
    /// this only in an app started as a role provider: it takes stdin over.
    pub fn embedded() -> Result<(Self, std::os::unix::net::UnixStream), Error> {
        use std::os::fd::FromRawFd;
        let fd = limen_fd()?;
        // SAFETY: `fd` is >= 0 (validated by `limen_fd`) and is the limend channel
        // portcullisd installed for this child, owned exclusively once at startup.
        let s = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        Self::embedded_on(s)
    }

    /// A standby engine's wait (navigator-islands.md D7): block on the limend
    /// channel until an island is asked for, and return the fetch socket
    /// limend sends first. Anything else, or limend hanging up, is an error,
    /// and the engine exits. Call before [`Child::embedded`], which then
    /// reads the frescod connection that follows.
    pub fn standby_fetch() -> io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::BorrowedFd;
        let fd = limen_fd()?;
        // SAFETY: `fd` is >= 0 (validated by `limen_fd`) and stays open for the
        // process's life; this only borrows it for one receive.
        let channel = unsafe { BorrowedFd::borrow_raw(fd) };
        let mut fds = portcullis_ipc::recv_fds(&channel, 1)?;
        match (fds.pop(), fds.is_empty()) {
            (Some(f), true) => Ok(f),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "a standby expects exactly its fetch socket")),
        }
    }

    /// [`Child::embedded`] on a given channel.
    pub fn embedded_on(s: std::os::unix::net::UnixStream) -> Result<(Self, std::os::unix::net::UnixStream), Error> {
        // The frescod descriptor comes first, before any aqueduct frame,
        // and is read before the channel is buffered.
        let mut fds = portcullis_ipc::recv_fds(&s, 1)?;
        let f = fds.pop().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no frescod connection from limend"))?;
        Ok((Self::wrap(Connection::wrap(s)?), std::os::unix::net::UnixStream::from(f)))
    }

    /// A system provider connecting to limend's socket.
    pub fn provider(path: impl AsRef<Path>, role: &str) -> Result<Self, Error> {
        let mut c = Self::wrap(Connection::connect(path)?);
        c.provide_role(role)?;
        Ok(c)
    }

    /// Offer `role` on this connection (system providers only).
    pub fn provide_role(&mut self, role: &str) -> Result<(), Error> {
        self.0.ok(op::PROVIDE, &proto::Provide { role: role.into() })
    }

    pub fn wrap(conn: Connection) -> Self {
        Child(Wire { conn, queued: VecDeque::new(), ev_op: op::EV_CHILD }, VecDeque::new())
    }

    /// The child's window for `embed` is open; `window` is its embed token.
    pub fn ready(&mut self, embed: EmbedId, window: WindowToken) -> Result<(), Error> {
        self.0.ok(op::READY, &proto::Ready { embed, window })
    }

    pub fn emit(&mut self, embed: EmbedId, bytes: Vec<u8>) -> Result<(), Error> {
        self.0.ok(op::EMIT, &proto::Emit { embed, bytes })
    }

    /// A role message with one descriptor, for a role that returns one (the
    /// picker's file): a regular file, read-only or read-write. limend
    /// narrows it to what that mode allows and refuses anything else with
    /// `BAD_FD`, or before the slot is attached with `NOT_ATTACHED`.
    pub fn emit_fd(&mut self, embed: EmbedId, bytes: Vec<u8>, fd: std::os::fd::BorrowedFd<'_>) -> Result<(), Error> {
        use std::os::fd::AsRawFd;
        match self.0.call_fds(op::EMIT_FD, &proto::Emit { embed, bytes }, &[fd.as_raw_fd()])? {
            Reply::Refused { reason } => Err(Error::Refused(reason)),
            _ => Ok(()),
        }
    }

    /// The share sheet only: the person chose `app` as the target for the
    /// parent of `embed` (a `share` embed this connection serves).
    pub fn choose(&mut self, embed: EmbedId, app: &str) -> Result<(), Error> {
        self.0.ok(op::CHOOSE, &proto::Choose { embed, app: app.into(), persona: None })
    }

    /// [`Child::choose`], for `app` in another of the person's personas
    /// (share-sheet.md §7).
    pub fn choose_in(&mut self, embed: EmbedId, app: &str, persona: &str) -> Result<(), Error> {
        self.0.ok(op::CHOOSE, &proto::Choose { embed, app: app.into(), persona: Some(persona.into()) })
    }

    /// Files spends the press that came with a "Show in Files" ask on its
    /// embed (scrinium.md §4.5); refused with `NO_PRESS` when it isn't a
    /// fresh press of the parent's.
    pub fn spend_show_press(&mut self, embed: EmbedId, press: [u8; 16]) -> Result<(), Error> {
        self.0.ok(op::SPEND_SHOW, &proto::ShowPress { embed, press })
    }

    /// Ask for picture-in-picture (`on`) or to go back into the slot.
    pub fn pip(&mut self, embed: EmbedId, on: bool, aspect: [u32; 2]) -> Result<(), Error> {
        self.0.ok(op::PIP, &proto::Pip { embed, on, aspect })
    }

    pub fn focus_out(&mut self, embed: EmbedId, forward: bool) -> Result<(), Error> {
        self.0.ok(op::FOCUS_OUT, &proto::FocusOut { embed, forward })
    }

    pub fn poll(&mut self, wait: Duration) -> Result<Option<ChildEvent>, Error> {
        let ev = self.0.poll(wait)?;
        // Its descriptor came with it (and, for an event queued during a
        // call, is in the queue in the same order).
        if matches!(ev, Some(ChildEvent::MessageFd { .. })) {
            if let Some(fd) = self.0.conn.take_fds(1).and_then(|mut v| v.pop()) {
                self.1.push_back(fd);
            }
        }
        Ok(ev)
    }

    /// The descriptor of the last [`ChildEvent::MessageFd`] polled.
    pub fn take_fd(&mut self) -> Option<std::os::fd::OwnedFd> {
        self.1.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limen_fd_rejects_negative_and_malformed() {
        assert_eq!(parse_limen_fd(None).unwrap(), 0);
        assert_eq!(parse_limen_fd(Some("")).unwrap(), 0);
        assert_eq!(parse_limen_fd(Some("0")).unwrap(), 0);
        assert_eq!(parse_limen_fd(Some("4")).unwrap(), 4);
        assert!(parse_limen_fd(Some("-1")).is_err());
        assert!(parse_limen_fd(Some("-42")).is_err());
        assert!(parse_limen_fd(Some("abc")).is_err());
    }
}
