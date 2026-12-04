//! Drawing the window with Pergola (mail.md §15.2): places on the left
//! (224 pt), the list in the middle (400 pt), the reader in the rest.
//! Placed by hand in points that grow with the text size, as Scrinium's
//! window is; the list's rows and the reader's lines are virtual lists, so
//! only what is in view is in the scene.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use atrium_chrome::{
    palette_trigger_hit, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar,
    PaletteEntry, PrimaryCta, QuickAccessBar, QuickAction, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use mail_engine::{files::PicturePart, Engine};
use mail_store::{flag, AccountId, FolderId, MsgId, Role, ThreadId};
use pergola::geom::{Axis, Rect};
use pergola::layout::FlexStyle;
use pergola::node::Node;
use pergola::theme::{font, radius, size::em, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, ScrollState, VirtualList};
use pergola::{Color, Event, Key, KeyEventKind, Mutable, TextStyle};

use crate::plain::{self, Plain};
use crate::sender::{self, Check, Sender};

pub fn side_w() -> f32 { em(224.0) }
/// The folded sidebar (§15.4): icons only.
pub fn rail_w() -> f32 { em(56.0) }

/// How the window is laid out for its width (§15.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// ≥ 1200 pt: places, list and reader side by side.
    Wide,
    /// 800–1200 pt: the places fold to icons; ≡ shows them over the list.
    Medium,
    /// < 800 pt: one column at a time, the list then the reader, with Back.
    Narrow,
}

pub fn layout_for(w: f32) -> Layout {
    if w >= em(1200.0) {
        Layout::Wide
    } else if w >= em(800.0) {
        Layout::Medium
    } else {
        Layout::Narrow
    }
}
/// The search box's row in the sidebar.
pub fn search_h() -> f32 { em(44.0) }
pub fn list_w() -> f32 { em(400.0) }
/// A list row: sender and time, subject, preview.
pub fn row_h() -> f32 { em(72.0) }

const THUMBNAIL_CACHE_MAX: usize = 128;

fn file_tile_h() -> f32 { em(108.0) }

fn list_width(w: f32) -> f32 {
    match layout_for(w) {
        Layout::Wide => list_w().min(w * 0.36),
        Layout::Medium => list_w().min((w - rail_w()) * 0.45),
        Layout::Narrow => w,
    }
}

fn file_columns(w: f32) -> usize {
    ((w - em(12.0)) / em(124.0)).floor().max(1.0) as usize
}
pub fn place_h() -> f32 { em(30.0) }
pub fn head_h() -> f32 { em(48.0) }
/// About 80 characters (§15.4): the reader's text is no wider.
pub fn read_max() -> f32 { em(600.0) }
/// One line of the reader: every item in it is this tall.
pub fn line_h() -> f32 { em(type_size::MD) * 1.5 }
/// The reader's heading: subject and people.
pub fn read_head_h() -> f32 { em(84.0) }
/// Indent per quote level, with its bar.
fn quote_w() -> f32 { em(14.0) }

/// One place in the sidebar.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub folder: FolderId,
    pub label: String,
    /// Shown above an account's first folder when there is more than one.
    pub account: Option<String>,
    pub count: usize,
    /// What the folder is for: the folded sidebar draws it as an icon.
    pub role: Role,
}

/// One row of the list: a conversation or a message.
#[derive(Debug, Clone, PartialEq)]
pub struct ListRow {
    pub thread: Option<ThreadId>,
    pub msg: MsgId,
    pub people: String,
    /// Messages in the conversation (1 for a message).
    pub count: usize,
    pub date: i64,
    pub subject: String,
    pub preview: String,
    pub unread: bool,
    pub flagged: bool,
}

/// A converted HTML document, shared (compared by identity, so the state
/// stays cheap to clone and compare).
#[derive(Debug, Clone)]
pub struct Doc(pub Rc<mail_schema::Document>);

impl PartialEq for Doc {
    fn eq(&self, o: &Doc) -> bool { Rc::ptr_eq(&self.0, &o.0) }
}

/// The doc-viewer's slot in Mail's window (mail.md §7.3, §15.1: the body
/// is a framed slot that can't draw over Mail's chrome).
pub const FRAME_SLOT: pergola::slot::SlotKey = 0x4d41_494c;

/// A message's body in the reader.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Body {
    pub invitation: bool,
    pub plain: Option<Plain>,
    /// The HTML body, shown in the doc-viewer when this message is framed.
    pub document: Option<Doc>,
    /// Said in place of the text, or before it.
    pub note: Option<String>,
    pub show_quoted: bool,
    pub show_signature: bool,
    /// Remote pictures still to load (§7.4): the bar says how many.
    pub remote: usize,
    /// "Load pictures" was pressed (or the sender is always loaded) and
    /// the fetch hasn't come back.
    pub loading: bool,
    /// Its attachments (§8.1).
    pub files: Vec<crate::files::File>,
    /// The sender's card (§14.3), from a verified sender only.
    pub card: Option<mail_schema::Card>,
    /// The OpenPGP line (§10.2): who signed, or why not.
    pub pgp: Option<(String, sender::Tone)>,
}

/// A message in the reader.
#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
    pub msg: MsgId,
    /// Its UID in the chosen folder, when it is there (a conversation can
    /// hold messages from other folders).
    pub here: Option<u32>,
    pub account: AccountId,
    /// From's address, for "Always for this sender".
    pub from: String,
    pub sender: Sender,
    pub to: String,
    pub date: String,
    pub preview: String,
    /// Open (its body shown) or folded to one line.
    pub open: bool,
    /// Unread when the conversation was opened: the "new" line goes before
    /// the first of them.
    pub new: bool,
    pub body: Option<Body>,
    /// The list it came from (§11.3), for Unsubscribe and Block.
    pub list: Option<mail_engine::senders::ListInfo>,
    /// "Unsubscribing…", or what came of it.
    pub list_note: Option<String>,
    /// Held by the screener: Accept or Refuse.
    pub held: bool,
    /// The S/MIME line (§10.1): who signed, or why not, or encrypted.
    pub smime: Option<(String, sender::Tone)>,
    /// Its lane and why (E10), for "Always …".
    pub lane: Option<(mail_engine::lanes::LaneKind, String)>,
    /// It came to one of the person's private addresses (§13.3).
    pub came_to: Option<mail_engine::private::CameTo>,
    /// "First message from this address", or "Looks like example.com, but
    /// is examp1e.com" (§7.5), and whether it warns.
    pub who: Option<(String, bool)>,
    /// Its files by name, from the index (the whole message need not be here).
    pub files: Vec<String>,
}

/// What the reader shows: a conversation, or one message.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub subject: String,
    pub people: String,
    pub msgs: Vec<Msg>,
    /// The message whose HTML body is in the doc-viewer: one at a time, the
    /// newest open one with HTML unless the person chose another.
    pub framed: Option<usize>,
    /// Bumped on every change, for the laid-out lines.
    pub version: u64,
    /// The folder the messages' `here` UIDs are in: the chosen folder, or
    /// for a search result the folder the message was found in.
    pub folder: Option<FolderId>,
    /// Its *Later* item, when it has one (§11.4).
    pub later: Option<(u64, mail_store::later::Later)>,
    /// Its dropped item (and when it was dropped), when it has no open one.
    pub dropped: Option<(u64, mail_store::later::Later, i64)>,
    /// When it was opened (a *Read* item closes once it has been open
    /// [`READ_SECS`] and seen to its end).
    pub opened: i64,
}

/// How long a conversation must be open, seen to its end, before its *Read*
/// item closes (§11.4).
pub const READ_SECS: i64 = 5;

impl Shown {
    /// The message most recently opened (the one keys act on).
    pub fn current(&self) -> Option<&Msg> {
        self.msgs.iter().rev().find(|m| m.open)
    }
}

/// The link bar's state: where the link goes, and what became of *Open*.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkBar {
    pub bar: Result<crate::links::Bar, String>,
    /// "Opening…", or why it wasn't opened.
    pub note: Option<String>,
}

/// An action that can still be undone.
#[derive(Debug, Clone, PartialEq)]
pub struct Undo {
    pub ops: Vec<u64>,
    /// A send waiting in the outbox (Undo takes it back to compose).
    pub send: Option<u64>,
    /// Later items dropped after 30 days overdue (Undo brings them back).
    pub later: Vec<u64>,
    /// A phishing report waiting in the outbox (Undo takes it back, unsent).
    pub report: Option<u64>,
    /// "Message archived", "Conversation deleted".
    pub label: String,
    pub until: i64,
}

/// The quick look pane (§8.1): one attachment, under the message list
/// in place of the HTML frame.
#[derive(Debug, Clone, PartialEq)]
pub struct LookPane {
    pub msg: MsgId,
    pub file: crate::files::File,
    pub body: LookBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LookBody {
    /// Text Mail draws itself; `cut` when there is more.
    Text { text: String, cut: bool },
    /// A viewer in [`LOOK_SLOT`], embedded by the app.
    Viewer,
    /// Nothing to show: why.
    No(String),
}

/// The system picker's slot while an attachment is saved (§8.2): over the
/// whole window, as Scrinium's picker draws there.
pub const PICK_SLOT: pergola::slot::SlotKey = 0x4d41_5056;

/// What prints for a message (printing.md §5.1): its subject, who and
/// when, and its text, which the app lays out as a PDF for the print sheet.
#[derive(Debug, Clone, PartialEq)]
pub struct PrintAsk {
    pub msg: MsgId,
    pub subject: String,
    pub head: String,
    pub text: String,
    pub attachments: Vec<String>,
}

/// An export (§6.5): what goes in the mbox file, and the name the
/// picker's Save suggests.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportAsk {
    pub what: mail_engine::export::What,
    pub name: String,
}

/// The quick look viewer's slot.
pub const LOOK_SLOT: pergola::slot::SlotKey = 0x4d41_4c4b;

/// What the person asked of an attachment that the app does (it has
/// Limen, portcullisd and the picker; the view has none of them).
#[derive(Debug, Clone, PartialEq)]
pub struct FileAsk {
    pub msg: MsgId,
    pub file: crate::files::File,
    pub act: FileAct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileAct {
    Sanitize { activation: [u8; 16] },
    /// Show it in a viewer in [`LOOK_SLOT`].
    Look,
    /// Open in its app (the person's default, or `app`: Open with…), with
    /// the press that asked.
    Open { activation: [u8; 16], app: Option<String> },
    /// Find the apps that open it (Open with…); the app answers with
    /// [`Mail::open_with_apps`].
    Apps,
    /// Save through the picker.
    Save,
}

/// Open with… for one attachment (§8.2).
#[derive(Debug, Clone, PartialEq)]
pub struct OpenWith {
    /// The message's place in the reader, and the file's in it.
    pub k: usize,
    pub i: usize,
    pub name: String,
    /// (id, name, default); `None` while asked; `Err` why not.
    pub apps: Option<Result<Vec<(String, String, bool)>, String>>,
}

/// A search (§11.2): what is typed, and what it finds. While it is up the
/// list shows its results in place of the chosen folder.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Search {
    pub query: String,
    /// Where the caret is in `query`.
    pub caret: usize,
    /// Keys go to the query (after `/`); Enter or Down hand them back to
    /// the list.
    pub typing: bool,
    pub hits: Vec<mail_engine::search::Hit>,
    /// The saved search this is, when one was chosen or saved.
    pub saved: Option<u32>,
    /// A view in place of a query (the newsletter lane, the screener's).
    pub view: Option<Lane>,
    /// The server was searched too: `Some(true)` while it is, `Some(false)`
    /// once it has been (§11.2).
    pub server: Option<bool>,
    /// Results before the server was searched.
    pub server_base: usize,
}

/// An answer to a Later item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Done,
    Drop,
    Now,
}

/// The views that aren't folders (§11.3, §15.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Everything set aside (§11.4), soonest first.
    Later,
    /// Items dropped (by hand, or 30 days overdue), latest first.
    Dropped,
    /// The inbox's lanes (E10).
    People,
    Updates,
    Newsletters,
    NewSenders,
    ScreenedOut,
    /// Every attachment across mail (§8.1).
    Files,
    SendStatus,
}

impl Lane {
    pub fn label(self) -> &'static str {
        match self {
            Lane::Later => "Later",
            Lane::Dropped => "Dropped",
            Lane::People => "People",
            Lane::Updates => "Updates",
            Lane::Newsletters => "Newsletters",
            Lane::NewSenders => "New senders",
            Lane::ScreenedOut => "Screened out",
            Lane::Files => "Files",
            Lane::SendStatus => "Send status",
        }
    }
}

/// A saved search in the sidebar (a smart folder).
#[derive(Debug, Clone, PartialEq)]
pub struct SavedPlace {
    pub id: u32,
    pub name: String,
    pub query: String,
}

/// The window's state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ui {
    pub search: Option<Search>,
    pub saved: Vec<SavedPlace>,
    /// The views shown under the folders, with a count where it matters.
    pub views: Vec<(Lane, usize)>,
    send_status_visible: bool,
    /// The plain-store line at the foot of the sidebar (§6.4a A2): the
    /// line, and whether this persona's mail is refused here.
    at_rest: Option<(&'static str, bool)>,
    send_rows: Vec<mail_engine::send::JmapSendRow>,
    /// The Files view's files and their total size (§8.1).
    pub files_total: (usize, u64),
    /// Later items past their time (the sidebar marks them).
    pub overdue: usize,
    /// The Later sheet (`l`): what it is for, then when.
    pub later_sheet: Option<u8>,
    /// Open with… (§8.2): the attachment and its apps, once known.
    pub open_with: Option<OpenWith>,
    /// The sheet's one-line note, and whether it is being typed (`n`).
    pub later_note: String,
    pub later_noting: bool,
    /// Quick look of an attachment (§8.1).
    pub look: Option<LookPane>,
    /// What became of Open or Save ("Opening in Atrium PDF…", or why not).
    pub file_note: Option<(String, i64)>,
    /// The picker is up for a Save.
    pub saving: bool,
    pub places: Vec<Place>,
    pub folder: Option<FolderId>,
    /// Conversations (true) or messages in the chosen folder.
    pub conversations: bool,
    /// Rows in the chosen folder.
    pub count: usize,
    /// The selected row.
    pub cursor: Option<usize>,
    pub reading: Option<Shown>,
    /// The link bar (§7.6), after a press on a link in a message.
    pub link: Option<LinkBar>,
    /// The last list action, undoable until `until` (§15.5).
    pub undo: Option<Undo>,
    /// Bumped whenever the index may have changed, to drop cached rows.
    pub gen: u64,
    /// The quick filters on (§11.7; `mail_engine::quick` bits).
    pub quick: u16,
    /// Section headers in the list (§11.7), off by default.
    pub group: Group,
    /// Sections folded, by label.
    pub folded: Vec<String>,
    /// The command palette (Ctrl-K, §15.5) while it is up.
    pub palette: Option<crate::palette::Palette>,
    /// The places shown over the list where they are folded (§15.4).
    pub side_open: bool,
    pub error: Option<String>,
}

const PAGE: usize = 100;

/// How the list is grouped (§11.7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Group {
    #[default]
    None,
    /// Today, Yesterday, This week, Earlier this month, then by month.
    Date,
    /// One person's mail together, the newest sender first.
    Sender,
    /// People, Updates, Newsletters (E10), in an inbox.
    Lane,
}

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Group::None => "No grouping",
            Group::Date => "By date",
            Group::Sender => "By sender",
            Group::Lane => "By lane",
        }
    }

    /// The next way, in an inbox (`lanes`) or another folder.
    fn next(self, lanes: bool) -> Group {
        match self {
            Group::None => Group::Date,
            Group::Date => Group::Sender,
            Group::Sender if lanes => Group::Lane,
            Group::Sender | Group::Lane => Group::None,
        }
    }

    /// As kept per folder in the store.
    pub fn code(self) -> u8 {
        match self {
            Group::None => 0,
            Group::Date => 1,
            Group::Sender => 2,
            Group::Lane => 3,
        }
    }

    pub fn from_code(c: u8) -> Group {
        match c {
            1 => Group::Date,
            2 => Group::Sender,
            3 => Group::Lane,
            _ => Group::None,
        }
    }
}

/// A section's header in a grouped list.
#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    pub label: String,
    /// Rows in it, and unread ones (kept when folded).
    pub rows: usize,
    pub unread: usize,
    pub folded: bool,
}

/// A line of a grouped list.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Header(Header),
    Row(ListRow),
}

/// The date section of wall-clock time `t` seen at wall-clock `now`.
pub fn date_section(t: i64, now: i64) -> String {
    let day = |x: i64| x.div_euclid(86_400);
    let ago = day(now) - day(t);
    let (y, m, _, _, _) = crate::civil_of(t);
    let (ny, nm, _, _, _) = crate::civil_of(now);
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    match ago {
        i64::MIN..=0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => "This week".into(),
        _ if (y, m) == (ny, nm) => "Earlier this month".into(),
        _ => format!("{} {y}", MONTHS[m as usize - 1]),
    }
}

/// `rows` (newest first) in sections, folded ones without their rows.
pub fn sections(rows: &[ListRow], group: Group, now: i64, folded: &[String]) -> Vec<Entry> {
    sections_by(rows, folded, |r| match group {
        Group::Date => date_section(mail_engine::clock::to_local(r.date), mail_engine::clock::to_local(now)),
        _ => r.people.split(", ").next().unwrap_or("").to_string(),
    })
}

/// `rows` in sections named by `label_of`, in order of first appearance.
pub fn sections_by(rows: &[ListRow], folded: &[String], mut label_of: impl FnMut(&ListRow) -> String) -> Vec<Entry> {
    let mut order: Vec<String> = Vec::new();
    let mut by: HashMap<String, Vec<&ListRow>> = HashMap::new();
    for r in rows {
        let label = label_of(r);
        let label = if label.is_empty() { "(no sender)".to_string() } else { label };
        if !by.contains_key(&label) {
            order.push(label.clone());
        }
        by.entry(label).or_default().push(r);
    }
    let mut out = Vec::new();
    for label in order {
        let rs = &by[&label];
        let folded = folded.contains(&label);
        out.push(Entry::Header(Header { label: label.clone(), rows: rs.len(), unread: rs.iter().filter(|r| r.unread).count(), folded }));
        if !folded {
            out.extend(rs.iter().map(|r| Entry::Row((*r).clone())));
        }
    }
    out
}

/// Rows read from the index a page at a time, for one `gen`.
#[derive(Default)]
struct Pages {
    gen: u64,
    folder: Option<FolderId>,
    pages: HashMap<usize, Vec<ListRow>>,
}

type GroupKey = (u64, FolderId, bool, u16, Group, Vec<String>);

/// Thread-safe actions queued from `HeaderBar` / `StatusBar` callbacks and
/// drained synchronously on the UI thread (preserving hardware activation tokens).
#[derive(Debug, Clone, PartialEq, Eq)]
enum MailChromeAct {
    GetMail,
    Reply,
    ReplyAll,
    Forward,
    Archive,
    Later,
    Junk,
    Delete,
    Print,
    Settings,
    Write(Option<[u8; 16]>),
    OpenPalette,
}

/// The engine and the state, shared by the view and its handlers.
#[derive(Clone)]
pub struct Mail {
    pub engine: Rc<Engine>,
    pub ui: Mutable<Ui>,
    /// Atrium Command Palette state (`Ctrl+K` and `Ctrl+Shift+P`), wired to `dirty`.
    pub palette_state: CommandPaletteState,
    /// `CapsuleTabs` active index (`0 = Conversations`, `1 = Messages`), wired to `dirty`.
    view_tab: Mutable<usize>,
    /// Pending actions from `HeaderBar` / `StatusBar` `Send + Sync` callbacks, wired to `dirty`.
    chrome_acts: Mutable<Vec<MailChromeAct>>,
    /// Hardware activation token captured on the latest `Write` CTA click.
    pub last_write_activation: Rc<RefCell<Option<[u8; 16]>>>,
    pages: Rc<RefCell<Pages>>,
    /// The chosen folder's rows that pass the quick filters, for one
    /// (gen, folder, conversations, filters).
    filtered: Rc<RefCell<Option<((u64, FolderId, bool, u16), Rc<Vec<ListRow>>)>>>,
    /// The grouped list, for one (gen, folder, conversations, filters,
    /// grouping, folded).
    grouped: Rc<RefCell<Option<(GroupKey, Rc<Vec<Entry>>)>>>,
    /// The chips' height as last drawn, above the list.
    chips_h: Rc<std::cell::Cell<f32>>,
    /// The list's scroll, to keep the cursor in view on j/k.
    list: Mutable<ScrollState>,
    reader: Mutable<ScrollState>,
    look_scroll: Mutable<ScrollState>,
    thumbnails: Mutable<VecDeque<(PicturePart, Option<pergola::node::Image>)>>,
    visible_pictures: Rc<RefCell<Vec<PicturePart>>>,
    size: Mutable<(f32, f32)>,
    now: Rc<dyn Fn() -> i64>,
    /// Whether the window is drawn dark (the doc-viewer is told).
    dark: Rc<std::cell::Cell<bool>>,
    /// Messages whose remote pictures the person asked for, for the app
    /// to fetch through Nuntius (§7.4); Mail itself has no network.
    pub invitation_ask: Rc<RefCell<Option<(MsgId,[u8;16])>>>,
    loads: Rc<RefCell<Vec<MsgId>>>,
    /// Monstrator's answer to *Open*, from the thread that asked.
    opened: std::sync::Arc<std::sync::Mutex<Option<Result<(), String>>>>,
    /// Where Monstrator listens.
    monstrator: Rc<std::path::PathBuf>,
    /// The named persona this instance runs in (Work), once portcullisd
    /// said; `None` for Personal or not yet known.
    pub persona: Rc<RefCell<Option<String>>>,
    /// Compose windows asked for, for the app to open.
    composes: Rc<RefCell<Vec<(mail_engine::compose::Compose, Option<u64>)>>>,
    /// Attachment asks for the app.
    asks: Rc<RefCell<Vec<FileAsk>>>,
    /// Print (⌃P) asked for, for the app.
    print: Rc<RefCell<Option<PrintAsk>>>,
    /// An export asked for (§6.5), for the app's picker.
    export: Rc<RefCell<Option<ExportAsk>>>,
    /// An import asked for (§6.5): the folder it goes into and its name.
    import: Rc<RefCell<Option<(FolderId, String)>>>,
    /// The search being typed.
    find: Rc<RefCell<pergola::text_edit::TextEdit>>,
    /// One-press unsubscribes for the app to POST through Nuntius.
    unsubs: Rc<RefCell<Vec<(MsgId, String)>>>,
    /// A server search asked for (§11.2): its words, for the app's sync
    /// thread.
    server_ask: Rc<RefCell<Option<mail_sync::ServerQuery>>>,
    /// Unwraps an encrypted message's content key with the person's
    /// private key (S/MIME, §10.1); none until the token or Arca can.
    pub unwrapper: Rc<RefCell<Option<Unwrapper>>>,
    pub oaep_unwrapper: Rc<RefCell<Option<OaepUnwrapper>>>,
    pub oaep_certificates: Rc<RefCell<Option<OaepCertificates>>>,
    /// The settings window was asked for (`,`, or the sidebar).
    settings_asked: Rc<std::cell::Cell<bool>>,
    /// "Get mail" (`g`): the sync thread looks now.
    get_asked: Rc<std::cell::Cell<bool>>,
}

/// See [`Mail::unwrapper`]: (certificate, wrapped key) → content key.
pub type Unwrapper = Rc<dyn Fn(&[u8], &[u8]) -> Result<Vec<u8>, String>>;
pub type OaepUnwrapper = Rc<dyn Fn(&[u8; 32], &[u8]) -> Result<Option<Vec<u8>>, String>>;
pub type OaepCertificates = Rc<dyn Fn() -> Result<Vec<Vec<u8>>, String>>;

/// A reader version never used before, even after the reader was empty
/// (the laid-out lines are cached by it).
fn next_version() -> u64 {
    static VERSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    VERSIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn addrs(l: &[mail_schema::Address]) -> String {
    l.iter().map(sender::name_of).collect::<Vec<_>>().join(", ")
}

impl Mail {
    /// The next visible, locally stored attachment that needs a thumbnail.
    pub fn next_thumbnail(&self) -> Option<PicturePart> {
        let cache = self.thumbnails.get_cloned();
        self.visible_pictures.borrow().iter().find(|part| !cache.iter().any(|(key, _)| key == *part)).cloned()
    }

    /// Keep both successes and refusals within a bounded, in-memory cache.
    pub fn thumbnail_ready(&self, part: PicturePart, image: Option<pergola::node::Image>) {
        let mut cache = self.thumbnails.get_cloned();
        if cache.len() == THUMBNAIL_CACHE_MAX {
            cache.pop_front();
        }
        cache.push_back((part, image));
        self.thumbnails.set(cache);
    }

    fn read_page(&self, folder: FolderId, conversations: bool, page: usize) -> Vec<ListRow> {
        let store = &self.engine.store;
        if conversations {
            store.conversations(folder, page * PAGE, PAGE).unwrap_or_default().into_iter().map(|c| ListRow {
                thread: Some(c.thread),
                msg: c.newest,
                people: c.people.join(", "),
                count: c.count,
                date: c.date,
                subject: c.subject,
                preview: c.preview,
                unread: c.unread,
                flagged: c.flagged,
            }).collect()
        } else {
            store.list(folder, page * PAGE, PAGE).unwrap_or_default().into_iter().map(|r| ListRow {
                thread: None,
                msg: r.msg,
                people: r.from,
                count: 1,
                date: r.date,
                subject: r.subject,
                preview: r.preview,
                unread: r.flags & flag::SEEN == 0,
                flagged: r.flags & flag::FLAGGED != 0,
            }).collect()
        }
    }

    /// The row at `i` of the chosen folder, reading its page if needed.
    pub fn row(&self, i: usize) -> Option<ListRow> {
        let ui = self.ui.get_cloned();
        if let Some(s) = &ui.search {
            return s.hits.get(i).map(|h| ListRow {
                thread: None,
                msg: h.msg,
                people: h.from.clone(),
                count: 1,
                date: h.date,
                subject: h.subject.clone(),
                preview: h.preview.clone(),
                unread: h.unread,
                flagged: false,
            });
        }
        let folder = ui.folder?;
        if ui.group != Group::None {
            return match self.entries(folder, &ui).get(i) {
                Some(Entry::Row(r)) => Some(r.clone()),
                _ => None,
            };
        }
        if ui.quick != 0 {
            return self.filtered_rows(folder, ui.conversations, ui.quick).get(i).cloned();
        }
        let mut p = self.pages.borrow_mut();
        if p.gen != ui.gen || p.folder != Some(folder) {
            *p = Pages { gen: ui.gen, folder: Some(folder), pages: HashMap::new() };
        }
        let page = i / PAGE;
        if !p.pages.contains_key(&page) {
            let rows = self.read_page(folder, ui.conversations, page);
            p.pages.insert(page, rows);
        }
        p.pages.get(&page).and_then(|r| r.get(i % PAGE)).cloned()
    }

    /// The rows of `folder` that pass `quick`, newest first (at most
    /// [`mail_engine::quick::SCAN_MAX`] rows looked through).
    fn filtered_rows(&self, folder: FolderId, conversations: bool, quick: u16) -> Rc<Vec<ListRow>> {
        let key = (self.ui.get_cloned().gen, folder, conversations, quick);
        if let Some((k, rows)) = &*self.filtered.borrow() {
            if *k == key {
                return rows.clone();
            }
        }
        let mut q = self.engine.quick(quick);
        let mut out = Vec::new();
        for page in 0..mail_engine::quick::SCAN_MAX.div_ceil(PAGE) {
            let rows = self.read_page(folder, conversations, page);
            let last = rows.len() < PAGE;
            out.extend(rows.into_iter().filter(|r| q.passes(r.msg, r.thread, r.unread, r.flagged)));
            if last {
                break;
            }
        }
        let rows = Rc::new(out);
        *self.filtered.borrow_mut() = Some((key, rows.clone()));
        rows
    }

    /// The grouped list's lines for `ui`'s grouping.
    fn entries(&self, folder: FolderId, ui: &Ui) -> Rc<Vec<Entry>> {
        let key = (ui.gen, folder, ui.conversations, ui.quick, ui.group, ui.folded.clone());
        if let Some((k, e)) = &*self.grouped.borrow() {
            if *k == key {
                return e.clone();
            }
        }
        let rows = self.filtered_rows(folder, ui.conversations, ui.quick);
        let e = Rc::new(if ui.group == Group::Lane {
            // People first, then Updates, then Newsletters.
            let mut rows: Vec<(usize, ListRow)> = rows.iter().map(|r| {
                let lane = self.engine.lane_of(r.msg).map(|l| l.0).unwrap_or(mail_engine::lanes::LaneKind::People);
                (lane as usize, r.clone())
            }).collect();
            rows.sort_by_key(|x| x.0);
            let order: Vec<ListRow> = rows.iter().map(|x| x.1.clone()).collect();
            let labels: HashMap<MsgId, &'static str> = rows.iter().map(|(k, r)| (r.msg, [mail_engine::lanes::LaneKind::People, mail_engine::lanes::LaneKind::Updates, mail_engine::lanes::LaneKind::Newsletters].into_iter().find(|l| *l as usize == *k).map_or("People", |l| l.label()))).collect();
            sections_by(&order, &ui.folded, |r| labels.get(&r.msg).copied().unwrap_or("People").to_string())
        } else {
            sections(&rows, ui.group, (self.now)(), &ui.folded)
        });
        *self.grouped.borrow_mut() = Some((key, e.clone()));
        e
    }

    /// The section header at line `i` of a grouped list.
    pub fn header(&self, i: usize) -> Option<Header> {
        let ui = self.ui.get_cloned();
        if ui.group == Group::None || ui.search.is_some() {
            return None;
        }
        match self.entries(ui.folder?, &ui).get(i) {
            Some(Entry::Header(h)) => Some(h.clone()),
            _ => None,
        }
    }

    /// Group the list the next way: none, by date, by sender (§11.7).
    pub fn next_group(&self) {
        let ui = self.ui.get_cloned();
        let inbox = ui.folder.and_then(|f| self.engine.store.folder(f).ok()).is_some_and(|f| f.role == Role::Inbox);
        self.set_group(ui.group.next(inbox));
    }

    /// Group the list `g`, kept for this folder (§11.7).
    pub fn set_group(&self, g: Group) {
        let mut ui = self.ui.get_cloned();
        ui.group = g;
        ui.folded.clear();
        if let Some(f) = ui.folder {
            if let Err(e) = self.engine.store.write(|w| w.set_grouping(f, g.code())) {
                ui.error = Some(format!("Couldn't keep the grouping: {e}"));
            }
        }
        self.relist(ui);
    }

    /// Keep the quick filters on as a saved search, "Inbox · Unread, To
    /// me", and show it (§11.7).
    pub fn save_filters(&self) {
        let ui = self.ui.get_cloned();
        let (Some(f), true) = (ui.folder, ui.quick != 0) else { return };
        let Ok(folder) = self.engine.store.folder(f) else { return };
        let label = ui.places.iter().find(|p| p.folder == f).map(|p| p.label.clone()).unwrap_or_else(|| folder.name.clone());
        let chips: Vec<&str> = mail_engine::quick::CHIPS.iter().filter(|(b, _)| ui.quick & b != 0).map(|(_, l)| *l).collect();
        let name = format!("{label} · {}", chips.join(", "));
        let query = format!("in:\"{}\" {}", folder.name, mail_engine::quick::query_of(ui.quick));
        match self.engine.store.save_search(&name, &query) {
            Ok(id) => {
                let mut ui = self.ui.get_cloned();
                let query_kept = query.clone();
                ui.saved.push(SavedPlace { id, name, query });
                ui.quick = 0;
                self.ui.set(ui);
                self.search_for(&query_kept, Some(id));
            }
            Err(e) => self.set_error(format!("Couldn't save the filters: {e}")),
        }
    }

    /// Fold or unfold the section `label`.
    pub fn fold(&self, label: &str) {
        let mut ui = self.ui.get_cloned();
        match ui.folded.iter().position(|l| l == label) {
            Some(k) => {
                ui.folded.remove(k);
            }
            None => ui.folded.push(label.to_string()),
        }
        self.relist(ui);
    }

    /// Set `ui` with the list read again from the top.
    fn relist(&self, mut ui: Ui) {
        ui.gen += 1;
        self.ui.set(ui.clone());
        ui.count = ui.folder.map_or(0, |f| self.count_with(f, ui.conversations, ui.quick));
        ui.cursor = None;
        ui.reading = None;
        self.ui.set(ui);
        self.list.set(ScrollState::default());
    }

    /// Where the list's first row starts, as last drawn: under the top
    /// `HeaderBar`, the list heading and the quick-filter chips.
    pub fn list_top(&self) -> f32 {
        HEADER_BAR_H + head_h() + self.chips_h.get()
    }

    /// Turn quick filter `bit` on or off (§11.7).
    pub fn toggle_quick(&self, bit: u16) {
        let mut ui = self.ui.get_cloned();
        // In a search, a chip is its operator in the words (§11.7).
        if let Some(q) = ui.search.as_ref().filter(|s| s.view.is_none()).map(|s| mail_engine::quick::toggle_in(&s.query, bit)) {
            let saved = None;
            drop(ui);
            self.search_for(&q, saved);
            return;
        }
        ui.quick ^= bit;
        self.relist(ui);
    }

    /// The chips on: the folder's, or those a search's words ask for.
    pub fn chips_on(&self, ui: &Ui) -> u16 {
        match &ui.search {
            Some(s) if s.view.is_none() => mail_engine::quick::bits_of(&s.query),
            _ => ui.quick,
        }
    }

    fn count_of(&self, folder: FolderId, conversations: bool) -> usize {
        self.count_with(folder, conversations, self.ui.get_cloned().quick)
    }

    fn count_with(&self, folder: FolderId, conversations: bool, quick: u16) -> usize {
        let ui = self.ui.get_cloned();
        if ui.group != Group::None && ui.search.is_none() {
            let ui = Ui { conversations, quick, folder: Some(folder), ..ui };
            return self.entries(folder, &ui).len();
        }
        if quick != 0 {
            return self.filtered_rows(folder, conversations, quick).len();
        }
        let s = &self.engine.store;
        if conversations { s.conversation_count(folder) } else { s.count(folder) }.unwrap_or(0)
    }

    /// Read the places again from the index (after a sync), keeping the
    /// chosen folder; the first time, choose the first inbox.
    pub fn refresh(&self) {
        let mut ui = self.ui.get_cloned();
        let store = &self.engine.store;
        let accounts = match store.accounts() {
            Ok(a) => a,
            Err(e) => {
                ui.error = Some(format!("Couldn't read the mail index: {e}"));
                self.ui.set(ui);
                return;
            }
        };
        ui.send_status_visible = accounts.iter().any(|(id, _)| {
            store.account_config(*id).ok().flatten()
                .is_some_and(|config| matches!(config.protocol, mail_store::Protocol::Jmap { .. }))
        });
        if ui.search.as_ref().is_some_and(|s| s.view == Some(Lane::SendStatus)) {
            self.refresh_send_status(&mut ui);
        }
        let many = accounts.len() > 1;
        let mut places = Vec::new();
        for (aid, a) in &accounts {
            let mut first = true;
            for (fid, f) in store.folders(*aid).unwrap_or_default() {
                if f.hidden {
                    continue;
                }
                places.push(Place {
                    folder: fid,
                    label: crate::folder_label(&f.name, f.role),
                    account: (many && first).then(|| a.name.clone()),
                    count: store.count(fid).unwrap_or(0),
                    role: f.role,
                });
                first = false;
            }
        }
        if ui.folder.is_none() || !places.iter().any(|p| Some(p.folder) == ui.folder) {
            let inbox = accounts.iter().find_map(|(aid, _)| {
                store.folders(*aid).ok()?.into_iter().find(|(_, f)| f.role == Role::Inbox && !f.hidden).map(|(id, _)| id)
            });
            ui.folder = inbox.or(places.first().map(|p| p.folder));
            ui.cursor = None;
            ui.reading = None;
            ui.group = ui.folder.map_or(Group::None, |f| Group::from_code(store.grouping(f).unwrap_or(0)));
            ui.folded.clear();
        }
        if let Some(f) = ui.folder {
            ui.conversations = store.view(f).unwrap_or(true);
            // The count reads the grouping from the window's state.
            if self.ui.get_cloned().group != ui.group {
                self.ui.set(Ui { gen: ui.gen + 1, ..ui.clone() });
                ui.gen += 1;
            }
            ui.count = self.count_of(f, ui.conversations);
        } else {
            ui.count = 0;
        }
        ui.saved = store.saved_searches().unwrap_or_default().into_iter().map(|(id, s)| SavedPlace { id, name: s.name, query: s.query }).collect();
        let now = (self.now)();
        match self.engine.later_drop_stale(now) {
            Ok(ids) if !ids.is_empty() => {
                let label = if ids.len() == 1 { "1 item 30 days overdue dropped".to_string() } else { format!("{} items 30 days overdue dropped", ids.len()) };
                ui.undo = Some(Undo { ops: Vec::new(), send: None, later: ids, report: None, label, until: now + mail_engine::UNDO_SECS });
            }
            Ok(_) => {}
            Err(e) => eprintln!("atrium-mail: Later: {e}"),
        }
        match self.engine.later_due(now) {
            Ok(n) if n > 0 => {
                ui.count = ui.folder.map_or(0, |f| self.count_of(f, ui.conversations));
            }
            Ok(_) => {}
            Err(e) => eprintln!("atrium-mail: Later: {e}"),
        }
        ui.overdue = self.engine.later_items().unwrap_or_default().iter().filter(|(_, l)| !l.back && l.due <= now).count();
        ui.views = self.views(&accounts.iter().map(|a| a.0).collect::<Vec<_>>());
        let mut files_total = None;
        if let Some(s) = &mut ui.search {
            // What sync brought in may match too; the row read stays put.
            if !s.typing {
                let shown: Option<MsgId> = ui.cursor.and_then(|c| s.hits.get(c)).map(|h| h.msg);
                s.hits = match s.view {
                    Some(v) => self.lane_hits(v),
                    None => self.engine.search(&mail_engine::search::parse(&s.query, false)).unwrap_or_default(),
                };
                if s.view == Some(Lane::Files) {
                    files_total = Some(self.files_total(&s.hits));
                }
                ui.cursor = shown.and_then(|m| s.hits.iter().position(|h| h.msg == m));
                if ui.cursor.is_none() {
                    ui.reading = None;
                }
            }
            ui.count = s.hits.len();
        }
        if let Some(t) = files_total {
            ui.files_total = t;
        }
        if ui.cursor.is_some_and(|c| c >= ui.count) {
            ui.cursor = None;
            ui.reading = None;
        }
        ui.places = places;
        ui.gen += 1;
        ui.error = None;
        self.ui.set(ui);
    }

    pub fn choose_folder(&self, folder: FolderId) {
        let mut ui = self.ui.get_cloned();
        if ui.folder == Some(folder) && ui.search.is_none() {
            return;
        }
        ui.search = None;
        ui.folder = Some(folder);
        ui.conversations = self.engine.store.view(folder).unwrap_or(true);
        ui.group = Group::from_code(self.engine.store.grouping(folder).unwrap_or(0));
        ui.folded.clear();
        self.relist(ui);
    }

    /// Conversations or messages for the chosen folder, remembered (§11.7).
    pub fn set_conversations(&self, on: bool) {
        let mut ui = self.ui.get_cloned();
        let Some(f) = ui.folder else { return };
        if ui.conversations == on {
            return;
        }
        if let Err(e) = self.engine.store.write(|w| w.set_view(f, on)) {
            ui.error = Some(format!("Couldn't keep that choice: {e}"));
        }
        ui.conversations = on;
        ui.count = self.count_of(f, on);
        ui.cursor = None;
        ui.reading = None;
        ui.gen += 1;
        self.ui.set(ui);
        self.list.set(ScrollState::default());
    }

    /// The window is now `w` x `h` points.
    pub fn set_size(&self, w: f32, h: f32) {
        if self.size.get() != (w, h) {
            self.size.set((w, h));
        }
    }

    /// A message's body, parsed alone in its own jail.
    fn body(&self, msg: MsgId) -> Body {
        // Encrypted and locked: opening it is asking to read it.
        let mut locked_note = None;
        if let Ok(m) = self.engine.store.message(msg) {
            if m.summary.encrypted && m.full.is_some() && !self.engine.is_unlocked(msg) {
                let result = if let Some(unwrap) = self.oaep_unwrapper.borrow().as_ref() {
                    let provisioned = self.oaep_certificates.borrow().as_ref()
                        .map_or_else(|| Ok(Vec::new()), |certs| certs());
                    provisioned.map_err(mail_engine::Error::Compose).and_then(|certs| {
                        self.engine.unlock_oaep(msg, &self.engine.my_oaep_certs(m.account, &certs), &**unwrap)
                    })
                } else if let Some(unwrap) = self.unwrapper.borrow().as_ref() {
                    self.engine.unlock(msg, &self.engine.my_certs(m.account, &[]), &**unwrap)
                } else {
                    Ok(false)
                };
                locked_note = match result {
                    Ok(true) => None,
                    Ok(false) => Some("This message is encrypted. Mail needs a supported S/MIME envelope and a matching key.".to_string()),
                    Err(e) => Some(format!("This message couldn't be decrypted: {e}")),
                };
            }
        }
        if let Some(note) = locked_note {
            return Body { plain: None, note: Some(note), ..Body::default() };
        }
        match self.engine.open(msg) {
            Ok(r) => {
                let remote = match (&r.document, self.engine.store.message(msg)) {
                    (Some(d), Ok(m)) => mail_engine::pictures::loadable(d).iter().filter(|(id, _)| !m.pictures.iter().any(|(k, _)| k == id)).count(),
                    _ => 0,
                };
                // A verified sender the person always loads: no bar, just load.
                let always = remote > 0
                    && matches!(r.summary.sender_check, mail_schema::SenderCheck::Verified { .. })
                    && self.engine.store.message(msg).ok().zip(r.summary.from.first()).is_some_and(|(m, f)| self.engine.store.always_pictures(m.account, &f.addr).unwrap_or(false));
                if always {
                    self.loads.borrow_mut().push(msg);
                }
                let note = match (&r.text, &r.document) {
                    _ if r.pgp_encrypted => Some("This message is encrypted with OpenPGP. Mail can't decrypt it here yet: reading it needs your private key in Arca, which is still to come.".to_string()),
                    (None, _) if r.summary.parts.iter().any(|p| p.kind == mail_schema::PartKind::Calendar) => None,
                    (None, _) => Some("Only the headers are here so far; the text comes with the next sync.".to_string()),
                    (Some(t), None) if r.has_html && t.trim().is_empty() => Some("This message's HTML couldn't be shown.".to_string()),
                    _ => None,
                };
                let plain = r.text.filter(|t| !t.trim().is_empty()).map(|t| plain::parse(&t));
                let files = r.attachments.iter().map(crate::files::file).collect();
                Body { invitation: r.summary.parts.iter().any(|p| p.kind == mail_schema::PartKind::Calendar), plain, document: r.document.map(|d| Doc(Rc::new(d))), note, show_quoted: false, show_signature: false, remote, loading: always, files, card: r.card, pgp: r.pgp.as_ref().map(sender::pgp_line) }
            }
            Err(e) => Body { plain: None, note: Some(format!("Couldn't open this message: {e}")), ..Body::default() },
        }
    }

    fn msg_of(&self, msg: MsgId, m: &mail_store::Message, flags: u32, folder: Option<FolderId>) -> Msg {
        let s = &m.summary;
        Msg {
            msg,
            here: m.locations.iter().find(|(f, _)| Some(*f) == folder).map(|l| l.1),
            account: m.account,
            from: s.from.first().map(|a| a.addr.clone()).unwrap_or_default(),
            sender: sender::sender(s),
            to: addrs(&s.to),
            date: crate::full_date(m.date),
            preview: s.preview.clone(),
            open: false,
            new: flags & flag::SEEN == 0,
            body: None,
            list: self.engine.list_of(msg).ok().flatten(),
            list_note: None,
            held: !m.held.is_empty(),
            smime: sender::smime_line(s),
            lane: self.engine.lane_of(msg).ok(),
            came_to: self.engine.came_to(msg),
            who: self.engine.sender_note(msg).ok().flatten().and_then(|n| who_line(&n, !m.held.is_empty())),
            files: mail_engine::files::files_of(s).into_iter().map(|f| f.0).collect(),
        }
    }

    /// Select row `i` and show its conversation or message: the newest
    /// message and any unread ones open, the others folded (§15.2).
    pub fn open(&self, i: usize) {
        if let Some(h) = self.header(i) {
            self.fold(&h.label);
            return;
        }
        let Some(row) = self.row(i) else { return };
        let store = &self.engine.store;
        // A search result is read where it was found: its first folder.
        let folder = if self.ui.get_cloned().search.is_some() {
            store.message(row.msg).ok().and_then(|m| m.locations.first().map(|l| l.0))
        } else {
            self.ui.get_cloned().folder
        };
        let mut msgs: Vec<Msg> = match row.thread {
            Some(t) => store.thread(t).unwrap_or_default().iter().map(|m| self.msg_of(m.msg, &m.message, m.flags, folder)).collect(),
            None => Vec::new(),
        };
        if msgs.is_empty() {
            if let Ok(m) = store.message(row.msg) {
                msgs.push(self.msg_of(row.msg, &m, if row.unread { 0 } else { flag::SEEN }, folder));
            }
        }
        let n = msgs.len();
        for (k, m) in msgs.iter_mut().enumerate() {
            if m.new || k + 1 == n {
                m.open = true;
                m.body = Some(self.body(m.msg));
            }
        }
        let mut people: Vec<String> = Vec::new();
        for m in &msgs {
            if !people.contains(&m.sender.name) {
                people.push(m.sender.name.clone());
            }
        }
        let framed = msgs.iter().rposition(|m| m.open && m.body.as_ref().is_some_and(|b| b.document.is_some()));
        // Opened is read (§11.1); the "new" line still marks where they start.
        let unread: Vec<u32> = msgs.iter().filter(|m| m.open && m.new).filter_map(|m| m.here).collect();
        let mut read_any = false;
        if let (false, Some(f)) = (unread.is_empty(), folder) {
            match self.engine.act(f, &unread, mail_engine::Action::Read(true)) {
                Ok(_) => read_any = true,
                Err(e) => eprintln!("atrium-mail: marking read: {e}"),
            }
        }
        let subject = msgs.first().and_then(|m| store.message(m.msg).ok()).map(|m| m.summary.subject).unwrap_or(row.subject);
        let mut ui = self.ui.get_cloned();
        let version = next_version();
        ui.cursor = Some(i);
        ui.link = None;
        if read_any {
            ui.gen += 1;
        }
        let later = msgs.last().and_then(|m| self.engine.later_of(m.msg).ok().flatten());
        let dropped = if later.is_some() { None } else { msgs.last().and_then(|m| self.engine.later_dropped_of(m.msg).ok().flatten()) };
        ui.reading = Some(Shown {
            subject: if subject.trim().is_empty() { "(no subject)".into() } else { subject },
            people: if n > 1 { format!("{} · {n} messages", people.join(", ")) } else { String::new() },
            msgs,
            framed,
            version,
            folder,
            later,
            dropped,
            opened: (self.now)(),
        });
        if read_any {
            if let Some(h) = ui.search.as_mut().and_then(|s| s.hits.get_mut(i)) {
                h.unread = false;
            }
        }
        self.ui.set(ui);
        self.reader.set(ScrollState::default());
    }

    fn change_reading(&self, f: impl FnOnce(&mut Shown)) {
        let mut ui = self.ui.get_cloned();
        if let Some(r) = &mut ui.reading {
            f(r);
            r.version = next_version();
            self.ui.set(ui);
        }
    }

    /// Open a folded message, or fold an open one.
    pub fn toggle(&self, k: usize) {
        let body = {
            let ui = self.ui.get_cloned();
            match ui.reading.as_ref().and_then(|r| r.msgs.get(k)) {
                Some(m) if !m.open && m.body.is_none() => Some(self.body(m.msg)),
                _ => None,
            }
        };
        self.change_reading(|r| {
            if let Some(m) = r.msgs.get_mut(k) {
                m.open = !m.open;
                if body.is_some() {
                    m.body = body;
                }
                let html = m.body.as_ref().is_some_and(|b| b.document.is_some());
                if m.open && html {
                    r.framed = Some(k);
                } else if !m.open && r.framed == Some(k) {
                    r.framed = r.msgs.iter().rposition(|m| m.open && m.body.as_ref().is_some_and(|b| b.document.is_some()));
                }
            }
        });
    }

    /// Open every folded message in the conversation that has files, so
    /// their strips show (§8.1, "all files in a thread").
    pub fn show_files(&self) {
        let ks: Vec<usize> = self.ui.get_cloned().reading.map(|r| r.msgs.iter().enumerate().filter(|(_, m)| !m.open && !m.files.is_empty()).map(|(k, _)| k).collect()).unwrap_or_default();
        for k in ks {
            self.toggle(k);
        }
    }

    /// Files from the open message's sender, across mail (§8.1).
    pub fn files_from_sender(&self) {
        let Some(from) = self.ui.get_cloned().reading.and_then(|r| r.current().or(r.msgs.last()).map(|m| m.from.clone())).filter(|f| !f.is_empty()) else { return };
        self.search_for(&format!("from:{from} has:attachment"), None);
    }

    /// Show message `k`'s HTML body in the doc-viewer.
    pub fn frame(&self, k: usize) {
        self.change_reading(|r| {
            if r.msgs.get(k).is_some_and(|m| m.body.as_ref().is_some_and(|b| b.document.is_some())) {
                r.framed = Some(k);
            }
        });
    }

    /// The document the doc-viewer should show now: its message and the
    /// document, and whether the window is dark.
    pub fn framed(&self) -> Option<(MsgId, Doc, bool)> {
        let ui = self.ui.get_cloned();
        if self.look_shown(&ui) {
            return None;
        }
        let r = ui.reading?;
        let m = r.msgs.get(r.framed?)?;
        Some((m.msg, m.body.as_ref()?.document.clone()?, self.dark.get()))
    }

    /// Whether the quick look pane is showing (its message is in the reader).
    fn look_shown(&self, ui: &Ui) -> bool {
        ui.look.as_ref().is_some_and(|l| ui.reading.as_ref().is_some_and(|r| r.msgs.iter().any(|m| m.msg == l.msg)))
    }

    /// The attachment `i` of message `k` in the reader.
    fn file_at(&self, k: usize, i: usize) -> Option<(MsgId, crate::files::File)> {
        let ui = self.ui.get_cloned();
        let m = ui.reading?.msgs.get(k)?.clone();
        Some((m.msg, m.body?.files.get(i)?.clone()))
    }

    /// Quick look (§8.1): text is drawn here; a viewer is the app's to embed.
    pub fn look_file(&self, k: usize, i: usize) {
        use crate::files::Look;
        let Some((msg, file)) = self.file_at(k, i) else { return };
        let body = match &file.look {
            Look::Text => match self.engine.attachment(msg, &file.which) {
                Ok(a) => {
                    let (text, cut) = crate::files::look_text(&a.bytes);
                    LookBody::Text { text, cut }
                }
                Err(e) => LookBody::No(format!("Couldn't read it: {e}")),
            },
            Look::Viewer { .. } => {
                self.asks.borrow_mut().push(FileAsk { msg, file: file.clone(), act: FileAct::Look });
                LookBody::Viewer
            }
            Look::No(why) => LookBody::No(why.clone()),
        };
        let mut ui = self.ui.get_cloned();
        ui.look = Some(LookPane { msg, file, body });
        self.ui.set(ui);
    }

    /// The viewer couldn't be embedded: say why in the pane.
    pub fn look_failed(&self, why: &str) {
        let mut ui = self.ui.get_cloned();
        if let Some(l) = &mut ui.look {
            l.body = LookBody::No(why.into());
            self.ui.set(ui);
        }
    }

    pub fn close_look(&self) {
        let mut ui = self.ui.get_cloned();
        if ui.look.take().is_some() {
            self.ui.set(ui);
        }
    }

    /// The attachment in the quick look pane, when a viewer shows it.
    pub fn looking(&self) -> Option<(MsgId, crate::files::File)> {
        let ui = self.ui.get_cloned();
        if !self.look_shown(&ui) {
            return None;
        }
        ui.look.filter(|l| l.body == LookBody::Viewer).map(|l| (l.msg, l.file))
    }

    /// Open in its app (§8.2): a press, and only what may be opened.
    pub fn open_file(&self, k: usize, i: usize, activation: Option<[u8; 16]>) {
        let Some((msg, file)) = self.file_at(k, i) else { return };
        if !file.can_open {
            self.file_note(file.warn.clone().unwrap_or_else(|| "No app opens this kind of file.".into()));
            return;
        }
        let Some(activation) = activation else {
            self.file_note("Open needs a press of the button.".into());
            return;
        };
        self.asks.borrow_mut().push(FileAsk { msg, file, act: FileAct::Open { activation, app: None } });
    }

    pub fn sanitize_file(&self, k: usize, i: usize, activation: Option<[u8; 16]>) {
        let Some((msg, file)) = self.file_at(k, i) else { return };
        if !file.can_open || mail_engine::attachments::CopyKind::from_mime(file.mime).is_none() { return; }
        let Some(activation) = activation else {
            self.file_note("Open sanitized copy needs a press.".into());
            return;
        };
        self.asks.borrow_mut().push(FileAsk { msg, file, act: FileAct::Sanitize { activation } });
    }

    /// Open with… (§8.2): ask which apps open it; the choices show when
    /// they come.
    pub fn ask_open_with(&self, k: usize, i: usize) {
        let Some((msg, file)) = self.file_at(k, i) else { return };
        if !file.can_open || file.mime.is_none() {
            self.file_note(file.warn.clone().unwrap_or_else(|| "No app opens this kind of file.".into()));
            return;
        }
        let name = file.name.clone();
        self.asks.borrow_mut().push(FileAsk { msg, file, act: FileAct::Apps });
        let mut ui = self.ui.get_cloned();
        ui.open_with = Some(OpenWith { k, i, name, apps: None });
        self.ui.set(ui);
    }

    /// The apps for the attachment Open with… asked about.
    pub fn open_with_apps(&self, name: &str, apps: Result<Vec<(String, String, bool)>, String>) {
        let mut ui = self.ui.get_cloned();
        if let Some(o) = ui.open_with.as_mut().filter(|o| o.name == name) {
            o.apps = Some(apps);
            self.ui.set(ui);
        }
    }

    /// Open the attachment in app `app`, chosen with a press.
    pub fn open_with(&self, app: &str, activation: Option<[u8; 16]>) {
        let Some(o) = self.ui.get_cloned().open_with else { return };
        let Some((msg, file)) = self.file_at(o.k, o.i) else { return };
        let Some(activation) = activation else {
            self.file_note("Open needs a press of the button.".into());
            return;
        };
        let mut ui = self.ui.get_cloned();
        ui.open_with = None;
        self.ui.set(ui);
        self.asks.borrow_mut().push(FileAsk { msg, file, act: FileAct::Open { activation, app: Some(app.to_string()) } });
    }

    pub fn close_open_with(&self) -> bool {
        let open = self.ui.get_cloned().open_with.is_some();
        if open {
            let mut ui = self.ui.get_cloned();
            ui.open_with = None;
            self.ui.set(ui);
        }
        open
    }

    /// Save through the picker (§8.2).
    pub fn save_file(&self, k: usize, i: usize) {
        let Some((msg, file)) = self.file_at(k, i) else { return };
        self.asks.borrow_mut().push(FileAsk { msg, file, act: FileAct::Save });
    }

    /// What the app should do with attachments now.
    pub fn take_file_asks(&self) -> Vec<FileAsk> {
        std::mem::take(&mut *self.asks.borrow_mut())
    }

    /// Print the message keys act on (⌃P): its text, as it reads.
    pub fn print_current(&self) -> bool {
        let ui = self.ui.get_cloned();
        let Some(r) = &ui.reading else { return false };
        let Some(m) = r.current() else { return false };
        if ui.saving {
            self.file_note("Finish saving first, then print".into());
            return true;
        }
        let text = match &m.body {
            Some(Body { plain: Some(p), .. }) => p.lines.iter().map(|l| format!("{}{}", "> ".repeat(l.depth as usize), l.text)).collect::<Vec<_>>().join("\n"),
            Some(Body { document: Some(d), .. }) => mail_compose::quote::text_of(&d.0.html),
            _ => {
                self.file_note("The full message is not available. Open it again before printing.".into());
                return true;
            }
        };
        let from = if m.from.is_empty() || m.sender.name == m.from { m.sender.name.clone() } else { format!("{} <{}>", m.sender.name, m.from) };
        let mut head = format!("From: {from}");
        if !m.to.is_empty() {
            head.push_str(&format!("\nTo: {}", m.to));
        }
        if !m.date.is_empty() {
            head.push_str(&format!("\nDate: {}", m.date));
        }
        *self.print.borrow_mut() = Some(PrintAsk {
            msg: m.msg, subject: r.subject.clone(), head, text,
            attachments: m.files.iter().map(|name| name.split_whitespace().collect::<Vec<_>>().join(" ")).collect(),
        });
        true
    }

    /// Export as mbox (§6.5): this folder, the results shown, or all mail.
    /// The app opens the picker's Save and writes the file.
    pub fn export(&self, e: crate::palette::Export) {
        use crate::palette::Export;
        use mail_engine::export::What;
        let ui = self.ui.get_cloned();
        if ui.saving {
            self.file_note("Finish saving first, then export".into());
            return;
        }
        let ask = match e {
            Export::Folder => {
                let Some(f) = ui.folder else { return };
                let name = ui.places.iter().find(|p| p.folder == f).map(|p| p.label.clone()).unwrap_or_else(|| "Mail".into());
                ExportAsk { what: What::Folder(f), name: mail_engine::export::file_name(&name) }
            }
            Export::Results => {
                let Some(s) = &ui.search else { return };
                if s.hits.is_empty() {
                    return;
                }
                let name = match (s.view, s.saved.and_then(|id| ui.saved.iter().find(|p| p.id == id))) {
                    (Some(v), _) => v.label().to_string(),
                    (None, Some(p)) => p.name.clone(),
                    (None, None) => s.query.clone(),
                };
                ExportAsk { what: What::Messages(s.hits.iter().map(|h| h.msg).collect()), name: mail_engine::export::file_name(&name) }
            }
            Export::Everything => ExportAsk { what: What::Everything, name: "All mail.mbox".into() },
        };
        *self.export.borrow_mut() = Some(ask);
    }

    /// Import an mbox file into the folder shown (§6.5): the app opens the
    /// picker, reads the file, and the messages go up to the server.
    pub fn import(&self) {
        let ui = self.ui.get_cloned();
        if ui.saving {
            self.file_note("Finish saving first, then import".into());
            return;
        }
        let Some(f) = ui.folder.filter(|_| ui.search.is_none()) else { return };
        let name = ui.places.iter().find(|p| p.folder == f).map(|p| p.label.clone()).unwrap_or_else(|| "this folder".into());
        *self.import.borrow_mut() = Some((f, name));
    }

    /// The import asked for, for the app.
    pub fn take_import(&self) -> Option<(FolderId, String)> {
        self.import.borrow_mut().take()
    }

    /// The export asked for, for the app.
    pub fn take_export(&self) -> Option<ExportAsk> {
        self.export.borrow_mut().take()
    }

    /// The print asked for, for the app.
    pub fn take_print(&self) -> Option<PrintAsk> {
        self.drain_chrome_acts();
        self.print.borrow_mut().take()
    }

    /// The picker for a Save is up, or gone.
    pub fn set_saving(&self, on: bool) {
        let mut ui = self.ui.get_cloned();
        if ui.saving != on {
            ui.saving = on;
            self.ui.set(ui);
        }
    }

    /// Show the plain-store line under the account list (§6.4a A2);
    /// `refused` when this persona's accounts don't sync here.
    pub fn set_at_rest(&self, line: Option<(&'static str, bool)>) {
        if self.ui.get_cloned().at_rest != line {
            let mut ui = self.ui.get_cloned();
            ui.at_rest = line;
            self.ui.set(ui);
        }
    }

    /// Say what became of Open or Save, for a few seconds.
    pub fn file_note(&self, note: String) {
        let mut ui = self.ui.get_cloned();
        ui.file_note = Some((note, (self.now)() + 6));
        self.ui.set(ui);
    }

    /// Show or hide a message's quoted tail or signature.
    pub fn unfold(&self, k: usize, quoted: bool) {
        self.change_reading(|r| {
            if let Some(b) = r.msgs.get_mut(k).and_then(|m| m.body.as_mut()) {
                if quoted { b.show_quoted = !b.show_quoted } else { b.show_signature = !b.show_signature }
            }
        });
    }

    /// "Always…" (§11.6): keep the open message's `i`th suggested rule and
    /// run it over the mail already in the inbox, with Undo for that.
    pub fn always(&self, i: usize) {
        let mut ui = self.ui.get_cloned();
        let Some(msg) = ui.reading.as_ref().and_then(|r| r.current().or(r.msgs.last())).map(|m| m.msg) else { return };
        let Some(rule) = self.engine.always_for(msg).into_iter().nth(i) else { return };
        let r = self.engine.add_rule(rule.clone()).map_err(|e| e.to_string()).and_then(|()| self.engine.run_rule(&rule).map_err(|e| e.to_string()));
        match r {
            Ok(ops) if !ops.is_empty() => {
                let n = ops.len();
                ui.undo = Some(Undo { ops, send: None, later: Vec::new(), report: None, label: format!("Rule kept; {n} message{} {}", if n == 1 { "" } else { "s" }, match rule.then {
                    mail_engine::rules::Then::Move(_) => "moved",
                    mail_engine::rules::Then::Flag => "flagged",
                    _ => "marked read",
                }), until: (self.now)() + mail_engine::UNDO_SECS });
                // Moved out of the inbox: the reader closes with it.
                if matches!(rule.then, mail_engine::rules::Then::Move(_)) && ui.reading.as_ref().and_then(|r| r.folder).and_then(|f| self.engine.store.folder(f).ok()).is_some_and(|f| f.role == mail_store::Role::Inbox) {
                    ui.reading = None;
                    ui.cursor = None;
                }
            }
            Ok(_) => ui.file_note = Some((format!("Rule kept: {}", rule.words()), (self.now)() + 4)),
            Err(e) => ui.error = Some(e),
        }
        // The list as it now is.
        if let (Some(f), None) = (ui.folder, &ui.search) {
            ui.count = self.count_of(f, ui.conversations);
        }
        ui.gen += 1;
        self.ui.set(ui);
    }

    /// Archive or delete what the reader shows (the conversation's
    /// messages in this folder): gone from the list at once, on the server
    /// after the undo window. The next row opens in its place.
    pub fn act(&self, action: mail_engine::Action) {
        let mut ui = self.ui.get_cloned();
        let (Some(folder), Some(r), Some(cursor)) = (ui.reading.as_ref().and_then(|r| r.folder), ui.reading.as_ref(), ui.cursor) else { return };
        let uids: Vec<u32> = r.msgs.iter().filter_map(|m| m.here).collect();
        if uids.is_empty() {
            return;
        }
        let label = match action {
            mail_engine::Action::Archive => "archived",
            mail_engine::Action::Delete => "deleted",
            mail_engine::Action::Junk(true) => "moved to Junk",
            mail_engine::Action::Junk(false) => "moved to the inbox",
            mail_engine::Action::Phishing => "reported as phishing",
            _ => "changed",
        };
        let what = if r.msgs.len() > 1 && ui.conversations { "Conversation" } else { "Message" };
        let msgs: Vec<MsgId> = r.msgs.iter().filter(|m| m.here.is_some()).map(|m| m.msg).collect();
        match self.engine.act(folder, &uids, action) {
            Ok(ops) if !ops.is_empty() => {
                let mut label = format!("{what} {label}");
                // In Work, to the company's report address too (§7.7).
                let mut report = None;
                if let (mail_engine::Action::Phishing, Some(to)) = (action, self.engine.prefs().report_to) {
                    match self.engine.report_phishing(&msgs, &to) {
                        Ok(Some(id)) => {
                            report = Some(id);
                            label = format!("{label} and sent to {to}");
                        }
                        Ok(None) => ui.error = Some(format!("Not sent to {to}: only its headers are here")),
                        Err(e) => ui.error = Some(format!("Couldn't send it to {to}: {e}")),
                    }
                }
                ui.undo = Some(Undo { ops, send: None, later: Vec::new(), report, label, until: (self.now)() + mail_engine::UNDO_SECS });
            }
            Ok(_) => return,
            Err(e) => {
                ui.error = Some(e.to_string());
                self.ui.set(ui);
                return;
            }
        }
        match &mut ui.search {
            // Out of the results too, as out of a folder's list.
            Some(s) => {
                if cursor < s.hits.len() {
                    s.hits.remove(cursor);
                }
                ui.count = s.hits.len();
            }
            None => ui.count = self.count_of(folder, ui.conversations),
        }
        ui.gen += 1;
        ui.reading = None;
        ui.cursor = None;
        ui.link = None;
        ui.error = None;
        let next = (ui.count > 0).then(|| cursor.min(ui.count - 1));
        self.ui.set(ui);
        if let Some(n) = next {
            self.open(n);
        }
    }

    /// The message being read is in the account's Junk folder.
    pub fn reading_junk(&self) -> bool {
        let folder = self.ui.get_cloned().reading.and_then(|r| r.folder);
        folder.and_then(|f| self.engine.store.folder(f).ok()).is_some_and(|f| f.role == mail_store::Role::Junk)
    }

    /// `!`: to Junk, or out of it to the inbox when read there; either way
    /// the server's filter is told (§7.7).
    pub fn junk(&self) {
        self.act(mail_engine::Action::Junk(!self.reading_junk()));
    }

    // ── search (§11.2) ──────────────────────────────────────────────

    /// Put the caret in the search (`/`), keeping what was typed.
    pub fn start_search(&self) {
        let mut ui = self.ui.get_cloned();
        if ui.search.as_ref().is_some_and(|s| s.view.is_some()) {
            ui.search = None;
        }
        let new = ui.search.is_none();
        let s = ui.search.get_or_insert_with(Search::default);
        s.typing = true;
        let mut e = self.find.borrow_mut();
        if e.text() != s.query {
            e.set_text(&s.query);
        }
        e.select_all();
        s.caret = e.caret();
        drop(e);
        if new {
            self.run_search(&mut ui);
        }
        self.ui.set(ui);
    }

    /// Show what `query` finds, as typed so far when `typing` (its last
    /// word matches the start of words).
    fn run_search(&self, ui: &mut Ui) {
        let Some(s) = &mut ui.search else { return };
        let q = mail_engine::search::parse(&s.query, s.typing);
        let got = match s.view {
            Some(v) => Ok(self.lane_hits(v)),
            None => self.engine.search(&q),
        };
        let total = (s.view == Some(Lane::Files)).then(|| got.as_ref().ok().map(|h| self.files_total(h))).flatten();
        if let Some(t) = total {
            ui.files_total = t;
        }
        let Some(s) = &mut ui.search else { return };
        s.hits = match got {
            Ok(h) => h,
            Err(e) => {
                ui.error = Some(format!("Couldn't search: {e}"));
                Vec::new()
            }
        };
        ui.count = s.hits.len();
        ui.cursor = None;
        ui.reading = None;
        ui.link = None;
        ui.gen += 1;
        self.list.set(ScrollState::default());
    }

    /// Search for `query` (a saved search's, or one from elsewhere).
    pub fn search_for(&self, query: &str, saved: Option<u32>) {
        let mut ui = self.ui.get_cloned();
        self.find.borrow_mut().set_text(query);
        ui.search = Some(Search { query: query.into(), caret: query.len(), typing: false, hits: Vec::new(), saved, view: None, server: None, server_base: 0 });
        self.run_search(&mut ui);
        self.ui.set(ui);
    }

    /// The views to show: Newsletters when there are any, the screener's
    /// when it is on or holds something.
    fn views(&self, accounts: &[AccountId]) -> Vec<(Lane, usize)> {
        let e = &self.engine;
        let mut out = vec![(Lane::Later, e.later_items().map(|l| l.len()).unwrap_or(0))];
        let dropped = e.later_dropped().map(|l| l.len()).unwrap_or(0);
        if dropped > 0 {
            out.push((Lane::Dropped, dropped));
        }
        if !accounts.is_empty() {
            // Unread inbox mail by lane, every account.
            let mut c = [0; 3];
            for a in accounts {
                if let Ok(n) = e.lane_unread(*a) {
                    for i in 0..3 {
                        c[i] += n[i];
                    }
                }
            }
            let [p, u, n] = c;
            out.extend([(Lane::People, p), (Lane::Updates, u), (Lane::Newsletters, n), (Lane::Files, 0)]);
        }
        let (mut new, mut refused, mut on) = (0, 0, false);
        for a in accounts {
            on |= e.screener(*a).unwrap_or(false);
            if let Ok((n, r)) = e.screened(*a) {
                new += n.len();
                refused += r.len();
            }
        }
        if on || new > 0 {
            out.push((Lane::NewSenders, new));
        }
        if refused > 0 {
            out.push((Lane::ScreenedOut, refused));
        }
        out
    }

    /// The files in `hits` and their total size.
    fn files_total(&self, hits: &[mail_engine::search::Hit]) -> (usize, u64) {
        hits.iter().flat_map(|h| &h.files).fold((0, 0), |(n, z), file| {
            (n + 1, z.saturating_add(file.size))
        })
    }

    /// A view's rows, every account, newest first.
    fn lane_hits(&self, lane: Lane) -> Vec<mail_engine::search::Hit> {
        let e = &self.engine;
        if lane == Lane::Later {
            // Soonest first, each with what it is for and when.
            let now = (self.now)();
            return e.later_items().unwrap_or_default().into_iter().filter_map(|(_, l)| {
                let newest = e.store.thread(l.thread).ok()?.last()?.msg;
                let mut h = e.hit(newest).or_else(|| e.hit(l.msg))?;
                let when = if l.back { "back".to_string() } else if l.due <= now { "overdue".to_string() } else { format!("{}", crate::date_text(l.due, now)) };
                let mut p = format!("{} · {when}", mail_engine::later::kind_label(l.kind));
                if l.pushed >= 3 {
                    p += &format!(" · pushed back {} times", l.pushed);
                }
                if !l.note.is_empty() {
                    p += &format!(" · {}", l.note);
                }
                h.preview = p;
                Some(h)
            }).collect();
        }
        if lane == Lane::Dropped {
            let now = (self.now)();
            return e.later_dropped().unwrap_or_default().into_iter().filter_map(|(_, l, at)| {
                let newest = e.store.thread(l.thread).ok()?.last()?.msg;
                let mut h = e.hit(newest).or_else(|| e.hit(l.msg))?;
                let mut p = format!("Dropped {} · was {}", crate::date_text(at, now), mail_engine::later::kind_label(l.kind));
                if !l.note.is_empty() {
                    p += &format!(" · {}", l.note);
                }
                h.preview = p;
                Some(h)
            }).collect();
        }
        if lane == Lane::Files {
            return e.search(&mail_engine::search::parse("has:attachment", false)).unwrap_or_default();
        }
        if lane == Lane::SendStatus {
            return Vec::new();
        }
        let mut ids = Vec::new();
        for (a, _) in e.store.accounts().unwrap_or_default() {
            match lane {
                Lane::Later | Lane::Dropped | Lane::Files | Lane::SendStatus => {}
                Lane::People => ids.extend(e.lane(a, mail_engine::lanes::LaneKind::People, mail_engine::search::RESULTS_MAX).unwrap_or_default()),
                Lane::Updates => ids.extend(e.lane(a, mail_engine::lanes::LaneKind::Updates, mail_engine::search::RESULTS_MAX).unwrap_or_default()),
                Lane::Newsletters => ids.extend(e.lane(a, mail_engine::lanes::LaneKind::Newsletters, mail_engine::search::RESULTS_MAX).unwrap_or_default()),
                Lane::NewSenders => ids.extend(e.screened(a).map(|s| s.0).unwrap_or_default()),
                Lane::ScreenedOut => ids.extend(e.screened(a).map(|s| s.1).unwrap_or_default()),
            }
        }
        let mut hits: Vec<_> = ids.into_iter().filter_map(|m| e.hit(m)).collect();
        hits.sort_by(|a, b| b.date.cmp(&a.date).then(b.msg.cmp(&a.msg)));
        hits
    }

    /// `l`: the Later sheet for what the reader shows, its kind chosen.
    pub fn ask_later(&self) {
        let mut ui = self.ui.get_cloned();
        let Some(r) = &ui.reading else { return };
        let Some(m) = r.msgs.last() else { return };
        let k = r.later.as_ref().map_or_else(|| self.engine.later_kind(m.msg), |(_, l)| l.kind);
        ui.later_note = r.later.as_ref().map(|(_, l)| l.note.clone()).unwrap_or_default();
        ui.later_noting = false;
        ui.later_sheet = Some(k);
        self.ui.set(ui);
    }

    /// `n` in the Later sheet: type its note.
    pub fn later_noting(&self, on: bool) {
        let mut ui = self.ui.get_cloned();
        if ui.later_sheet.is_some() {
            ui.later_noting = on;
            self.ui.set(ui);
        }
    }

    /// A key while the note has the caret: text, Backspace, and Enter or
    /// Escape to stop typing.
    fn later_note_key(&self, key: &Key, chars: &str) -> bool {
        let mut ui = self.ui.get_cloned();
        match key {
            Key::Enter | Key::Escape | Key::Tab => ui.later_noting = false,
            Key::Backspace => {
                ui.later_note.pop();
            }
            Key::Char => {
                let mut n = ui.later_note.clone();
                n.push_str(chars);
                let n = mail_engine::later::clean_note(&n);
                // Keep a trailing space while typing.
                ui.later_note = if chars.ends_with(' ') && !n.is_empty() && n.len() < mail_engine::later::NOTE_MAX { n + " " } else { n };
            }
            _ => return false,
        }
        self.ui.set(ui);
        true
    }

    pub fn later_kind(&self, k: u8) {
        let mut ui = self.ui.get_cloned();
        if ui.later_sheet.is_some() {
            ui.later_sheet = Some(k);
            self.ui.set(ui);
        }
    }

    pub fn close_later_sheet(&self) {
        let mut ui = self.ui.get_cloned();
        ui.later_sheet = None;
        ui.later_noting = false;
        self.ui.set(ui);
    }

    /// Set what the reader shows aside until `when`: it leaves the list and
    /// the next opens, as after Archive.
    pub fn later(&self, when: mail_engine::later::When) {
        let mut ui = self.ui.get_cloned();
        let (Some(k), Some(r)) = (ui.later_sheet.take(), ui.reading.as_ref()) else { return };
        let Some(msg) = r.msgs.last().map(|m| m.msg) else { return };
        let cursor = ui.cursor;
        ui.later_noting = false;
        let note = std::mem::take(&mut ui.later_note);
        match self.engine.set_later(msg, k, when.at((self.now)()), &note) {
            Ok(_) => {
                self.get_asked.set(true);
                ui.undo = None;
                ui.file_note = Some((format!("Set aside: {}", when.label().to_lowercase()), (self.now)() + 4));
            }
            Err(e) => {
                ui.error = Some(format!("Couldn't set it aside: {e}"));
                self.ui.set(ui);
                return;
            }
        }
        self.after_leaving(ui, cursor);
    }

    /// `d`: the reader's Later item is done (§11.4).
    pub fn later_done(&self) -> bool {
        self.later_answer(Answer::Done)
    }

    /// `x`: the reader's Later item is dropped (kept in *Dropped*).
    pub fn later_drop(&self) -> bool {
        self.later_answer(Answer::Drop)
    }

    /// *Do it now*: the item is back in the inbox at once.
    pub fn later_now(&self) -> bool {
        self.later_answer(Answer::Now)
    }

    /// *Make it someday*: 30 days out, kind and note kept.
    pub fn later_someday(&self) -> bool {
        let ui = self.ui.get_cloned();
        let Some(r) = ui.reading.as_ref() else { return false };
        let (Some((_, l)), Some(m)) = (r.later.clone(), r.msgs.last()) else { return false };
        if let Err(e) = self.engine.set_later(m.msg, l.kind, mail_engine::later::When::Someday.at((self.now)()), "") {
            self.set_error(format!("Couldn't set it aside: {e}"));
            return true;
        }
        self.get_asked.set(true);
        let mut ui = self.ui.get_cloned();
        ui.file_note = Some(("Set aside: someday".into(), (self.now)() + 4));
        let cursor = ui.cursor;
        self.after_leaving(ui, cursor);
        true
    }

    /// `u` on a dropped conversation: its item is open again.
    pub fn later_restore(&self) -> bool {
        let ui = self.ui.get_cloned();
        let Some((id, _, _)) = ui.reading.as_ref().and_then(|r| r.dropped.clone()) else { return false };
        match self.engine.later_undrop(id) {
            Ok(true) => {}
            Ok(false) => {
                self.set_error("It has another Later item now".into());
                return true;
            }
            Err(e) => {
                self.set_error(format!("Couldn't restore it: {e}"));
                return true;
            }
        }
        let mut ui = self.ui.get_cloned();
        ui.file_note = Some(("Restored to Later".into(), (self.now)() + 3));
        let cursor = ui.cursor;
        if ui.search.as_ref().is_some_and(|s| s.view == Some(Lane::Dropped)) {
            self.after_leaving(ui, cursor);
        } else {
            if let Some(r) = &mut ui.reading {
                let last = r.msgs.last().map(|m| m.msg);
                r.dropped = None;
                r.later = last.and_then(|m| self.engine.later_of(m).ok().flatten());
                r.version = next_version();
            }
            ui.gen += 1;
            ui.views = self.views(&self.engine.store.accounts().unwrap_or_default().iter().map(|a| a.0).collect::<Vec<_>>());
            self.ui.set(ui);
        }
        true
    }

    fn later_answer(&self, a: Answer) -> bool {
        let ui = self.ui.get_cloned();
        let Some((id, _)) = ui.reading.as_ref().and_then(|r| r.later.clone()) else { return false };
        let (done, label) = match a {
            Answer::Done => (self.engine.later_done(id), "Done"),
            Answer::Drop => (self.engine.later_drop(id, (self.now)()), "Dropped"),
            Answer::Now => (self.engine.later_now(id, (self.now)()), "Back in the inbox"),
        };
        if let Err(e) = done {
            self.set_error(format!("Couldn't close it: {e}"));
            return true;
        }
        self.get_asked.set(true);
        let mut ui = self.ui.get_cloned();
        ui.file_note = Some((label.into(), (self.now)() + 3));
        if a == Answer::Now {
            if let Some(r) = &mut ui.reading {
                let last = r.msgs.last().map(|m| m.msg);
                r.later = last.and_then(|m| self.engine.later_of(m).ok().flatten());
                r.version = next_version();
            }
            ui.gen += 1;
            if let Some(f) = ui.folder.filter(|_| ui.search.is_none()) {
                ui.count = self.count_of(f, ui.conversations);
            }
            self.ui.set(ui);
            return true;
        }
        let cursor = ui.cursor;
        if ui.search.as_ref().is_some_and(|s| s.view == Some(Lane::Later)) {
            self.after_leaving(ui, cursor);
        } else {
            if let Some(r) = &mut ui.reading {
                let last = r.msgs.last().map(|m| m.msg);
                r.later = None;
                r.dropped = if a == Answer::Drop { last.and_then(|m| self.engine.later_dropped_of(m).ok().flatten()) } else { None };
                r.version = next_version();
            }
            ui.gen += 1;
            ui.views = self.views(&self.engine.store.accounts().unwrap_or_default().iter().map(|a| a.0).collect::<Vec<_>>());
            if let Some(f) = ui.folder.filter(|_| ui.search.is_none()) {
                ui.count = self.count_of(f, ui.conversations);
            }
            self.ui.set(ui);
        }
        true
    }

    /// The row read has left the list (set aside, done): read the list
    /// again and open the one now at `cursor`.
    fn after_leaving(&self, mut ui: Ui, cursor: Option<usize>) {
        ui.views = self.views(&self.engine.store.accounts().unwrap_or_default().iter().map(|a| a.0).collect::<Vec<_>>());
        ui.reading = None;
        ui.cursor = None;
        ui.link = None;
        ui.gen += 1;
        if ui.search.is_some() {
            self.run_search(&mut ui);
        } else if let Some(f) = ui.folder {
            ui.count = self.count_of(f, ui.conversations);
        }
        let next = cursor.filter(|_| ui.count > 0).map(|c| c.min(ui.count - 1));
        self.ui.set(ui);
        if let Some(n) = next {
            self.open(n);
        }
    }

    /// Show a view in the list.
    pub fn show_view(&self, lane: Lane) {
        let mut ui = self.ui.get_cloned();
        self.find.borrow_mut().set_text("");
        ui.search = Some(Search { view: Some(lane), ..Search::default() });
        self.run_search(&mut ui);
        if lane == Lane::SendStatus {
            self.refresh_send_status(&mut ui);
        }
        self.ui.set(ui);
    }

    fn refresh_send_status(&self, ui: &mut Ui) {
        match self.engine.jmap_send_rows() {
            Ok(rows) => ui.send_rows = rows,
            Err(e) => eprintln!("atrium-mail: Send status: {e}"),
        }
    }

    /// Unsubscribe from message `k`'s list (§11.3): one press does it where
    /// the list allows (a POST the app makes through Nuntius); a mailto one
    /// opens a filled message to send; a web one goes to the link bar.
    pub fn unsubscribe(&self, k: usize) {
        use mail_engine::senders::Unsubscribe;
        let ui = self.ui.get_cloned();
        let Some(m) = ui.reading.as_ref().and_then(|r| r.msgs.get(k)).cloned() else { return };
        let Some(l) = m.list.clone() else { return };
        let note = match &l.how {
            Some(Unsubscribe::OneClick(url)) => {
                self.unsubs.borrow_mut().push((m.msg, url.clone()));
                "Unsubscribing…".to_string()
            }
            Some(Unsubscribe::Mail(link)) => match self.engine.compose_mailto(l.account, link) {
                Ok(c) => {
                    self.composes.borrow_mut().push((c, None));
                    self.set_list_state(&l, mail_store::senders::list::UNSUBSCRIBED);
                    "Send the message that opened to finish unsubscribing.".to_string()
                }
                Err(e) => format!("Couldn't write the unsubscribe message: {e}"),
            },
            Some(Unsubscribe::Web(url)) => {
                self.link(url);
                self.set_list_state(&l, mail_store::senders::list::UNSUBSCRIBED);
                "The list's page says how to unsubscribe: press Open below.".to_string()
            }
            None => "This list doesn't say how to unsubscribe.".to_string(),
        };
        self.change_reading(|r| {
            if let Some(x) = r.msgs.get_mut(k) {
                x.list_note = Some(note);
            }
        });
    }

    /// The one-press unsubscribes for the app to make.
    /// Open the settings window.
    pub fn ask_settings(&self) {
        self.settings_asked.set(true);
    }

    pub fn take_settings_ask(&self) -> bool {
        self.drain_chrome_acts();
        self.settings_asked.take()
    }

    /// Look for new mail now.
    pub fn get_mail(&self) {
        self.get_asked.set(true);
    }

    pub fn take_get_mail(&self) -> bool {
        self.drain_chrome_acts();
        self.get_asked.take()
    }

    /// Search the server for the search's words (§11.2), for mail outside
    /// what is kept here; what it finds joins the results.
    pub fn search_server(&self) {
        let mut ui = self.ui.get_cloned();
        let Some(s) = &mut ui.search else { return };
        if s.view.is_some() || s.server.is_some() {
            return;
        }
        let words = mail_engine::search::parse(&s.query, false).server_query();
        if words.is_empty() {
            return;
        }
        s.server = Some(true);
        s.server_base = s.hits.len();
        *self.server_ask.borrow_mut() = Some(words);
        self.ui.set(ui);
    }

    pub fn take_server_search(&self) -> Option<mail_sync::ServerQuery> {
        self.server_ask.borrow_mut().take()
    }

    /// What the server search found: the results again, and a note.
    pub fn server_searched(&self, r: Result<usize, String>) {
        let mut ui = self.ui.get_cloned();
        let Some(s) = &mut ui.search else { return };
        s.server = Some(false);
        let before = s.server_base;
        self.run_search(&mut ui);
        let more = ui.count.saturating_sub(before);
        let note = match r {
            Ok(_) if more > 0 => format!("{more} more found on the server"),
            Ok(_) => "Nothing more on the server".to_string(),
            Err(e) => format!("Couldn't search the server: {e}"),
        };
        ui.file_note = Some((note, (self.now)() + 5));
        self.ui.set(ui);
    }

    pub fn take_unsubscribes(&self) -> Vec<(MsgId, String)> {
        std::mem::take(&mut *self.unsubs.borrow_mut())
    }

    /// What came of a one-press unsubscribe.
    pub fn unsubscribed(&self, msg: MsgId, r: Result<(), String>) {
        let list = self.engine.list_of(msg).ok().flatten();
        let note = match (&r, &list) {
            (Ok(()), Some(l)) => {
                self.set_list_state(l, mail_store::senders::list::UNSUBSCRIBED);
                None
            }
            (Ok(()), None) => None,
            (Err(e), _) => Some(format!("Couldn't unsubscribe: {e}")),
        };
        self.change_reading(|r| {
            for m in r.msgs.iter_mut().filter(|m| m.msg == msg) {
                m.list_note = note.clone();
            }
        });
    }

    /// Mail from this message's sender (or its list) goes to `lane` from
    /// now on: a rule of the person's own, first in the list.
    pub fn always_lane(&self, k: usize, lane: mail_engine::lanes::LaneKind) {
        use mail_engine::lanes::When;
        let ui = self.ui.get_cloned();
        let Some(m) = ui.reading.as_ref().and_then(|r| r.msgs.get(k)).cloned() else { return };
        let (when, who) = match m.list.as_ref().filter(|l| l.key.contains('.') && !l.key.contains('@')) {
            Some(l) => (When::List(l.key.clone()), l.name.clone()),
            None => (When::From(m.from.to_ascii_lowercase()), m.from.clone()),
        };
        if let Err(e) = self.engine.always_lane(when, lane) {
            self.set_error(format!("Couldn't keep the rule: {e}"));
            return;
        }
        let lanes: Vec<_> = ui.reading.as_ref().map(|r| r.msgs.iter().map(|m| self.engine.lane_of(m.msg).ok()).collect()).unwrap_or_default();
        self.change_reading(|r| {
            for (m, l) in r.msgs.iter_mut().zip(lanes) {
                m.lane = l;
            }
        });
        let mut ui = self.ui.get_cloned();
        ui.file_note = Some((format!("Mail from {who} goes to {} from now on", lane.label()), (self.now)() + 4));
        self.ui.set(ui);
    }

    /// Turn the private address message `k` came to off (its mail goes to
    /// Trash from now on) or on again.
    pub fn private_off(&self, k: usize, off: bool) {
        let ui = self.ui.get_cloned();
        let Some(m) = ui.reading.as_ref().and_then(|r| r.msgs.get(k)).cloned() else { return };
        let Some(c) = &m.came_to else { return };
        if let Err(e) = self.engine.set_private_off(m.account, &c.addr, off) {
            self.set_error(format!("Couldn't change it: {e}"));
            return;
        }
        let now: Vec<_> = ui.reading.as_ref().map(|r| r.msgs.iter().map(|m| self.engine.came_to(m.msg)).collect()).unwrap_or_default();
        self.change_reading(|r| {
            for (m, c) in r.msgs.iter_mut().zip(now) {
                m.came_to = c;
            }
        });
        let mut ui = self.ui.get_cloned();
        ui.file_note = Some((if off { format!("{} is off: its mail goes to Trash", c.addr) } else { format!("{} is on again", c.addr) }, (self.now)() + 4));
        self.ui.set(ui);
    }

    /// "Block future mail from this list" (or take the block away).
    pub fn block_list(&self, k: usize, on: bool) {
        let ui = self.ui.get_cloned();
        let Some(l) = ui.reading.as_ref().and_then(|r| r.msgs.get(k)).and_then(|m| m.list.clone()) else { return };
        use mail_store::senders::list;
        self.set_list_state(&l, if on { list::BLOCKED } else { list::UNSUBSCRIBED });
    }

    fn set_list_state(&self, l: &mail_engine::senders::ListInfo, state: u8) {
        if let Err(e) = self.engine.set_list(l.account, &l.key, state) {
            self.set_error(format!("Couldn't keep that: {e}"));
            return;
        }
        let key = l.key.clone();
        self.change_reading(|r| {
            for m in &mut r.msgs {
                if let Some(x) = m.list.as_mut().filter(|x| x.key == key) {
                    x.state = state;
                }
            }
        });
    }

    /// Accept (or refuse) the sender of held message `k` (§11.3).
    pub fn screen(&self, k: usize, accept: bool) {
        let ui = self.ui.get_cloned();
        let Some(m) = ui.reading.as_ref().and_then(|r| r.msgs.get(k)).cloned() else { return };
        let r = if accept { self.engine.accept_sender(m.account, &m.from) } else { self.engine.refuse_sender(m.account, &m.from) };
        if let Err(e) = r {
            self.set_error(format!("Couldn't keep that: {e}"));
            return;
        }
        let mut ui = self.ui.get_cloned();
        ui.views = self.views(&self.engine.store.accounts().unwrap_or_default().iter().map(|a| a.0).collect::<Vec<_>>());
        if ui.search.as_ref().is_some_and(|s| s.view.is_some()) {
            self.run_search(&mut ui);
        } else if let Some(r) = &mut ui.reading {
            for x in r.msgs.iter_mut().filter(|x| x.from.eq_ignore_ascii_case(&m.from)) {
                x.held = !accept;
            }
            r.version = next_version();
        }
        ui.gen += 1;
        self.ui.set(ui);
    }

    /// Back to the chosen folder.
    pub fn end_search(&self) {
        let mut ui = self.ui.get_cloned();
        if ui.search.take().is_none() {
            return;
        }
        self.find.borrow_mut().set_text("");
        ui.count = ui.folder.map_or(0, |f| self.count_of(f, ui.conversations));
        ui.cursor = None;
        ui.reading = None;
        ui.link = None;
        ui.gen += 1;
        self.ui.set(ui);
        self.list.set(ScrollState::default());
    }

    /// A key while the search has the caret. Escape ends the search (or
    /// clears it first); Enter and Down go to the results.
    fn search_key(&self, key: &Key, modifiers: pergola::event::Modifiers, chars: &str) -> bool {
        use pergola::text_edit::KeyOutcome;
        let mut ui = self.ui.get_cloned();
        match key {
            Key::Escape => {
                if self.find.borrow().text().is_empty() {
                    self.end_search();
                } else {
                    self.find.borrow_mut().set_text("");
                    if let Some(s) = &mut ui.search {
                        s.query.clear();
                        s.caret = 0;
                        s.saved = None;
                    }
                    self.run_search(&mut ui);
                    self.ui.set(ui);
                }
                return true;
            }
            Key::Down | Key::Enter => {
                if let Some(s) = &mut ui.search {
                    s.typing = false;
                }
                // Whole words now, not the start of the last one.
                self.run_search(&mut ui);
                let any = ui.count > 0;
                self.ui.set(ui);
                if any {
                    self.open(0);
                }
                return true;
            }
            _ => {}
        }
        let mut e = self.find.borrow_mut();
        let outcome = e.key(*key, modifiers, chars);
        let handled = outcome != KeyOutcome::Ignored;
        let changed = match outcome {
            KeyOutcome::Changed => true,
            KeyOutcome::Paste => pergola::clipboard::paste_text().ok().flatten().is_some_and(|t| e.insert(&t.replace(['\r', '\n'], " "))),
            KeyOutcome::Copy(t) => {
                let _ = pergola::clipboard::copy_text(&t, false);
                false
            }
            _ => false,
        };
        let (text, caret) = (e.text().to_string(), e.caret());
        drop(e);
        let Some(s) = &mut ui.search else { return handled };
        s.caret = caret;
        if changed && text != s.query {
            s.query = text;
            s.saved = None;
            s.server = None;
            self.run_search(&mut ui);
        }
        self.ui.set(ui);
        handled
    }

    /// Keep the search as a place in the sidebar, named by its query.
    pub fn save_search(&self) {
        let mut ui = self.ui.get_cloned();
        let Some(s) = &mut ui.search else { return };
        let q = s.query.trim().to_string();
        if q.is_empty() || s.saved.is_some() {
            return;
        }
        match self.engine.store.save_search(&q, &q) {
            Ok(id) => {
                s.saved = Some(id);
                ui.saved.push(SavedPlace { id, name: q.clone(), query: q });
            }
            Err(e) => ui.error = Some(format!("Couldn't save the search: {e}")),
        }
        self.ui.set(ui);
    }

    /// Take a saved search out of the sidebar.
    pub fn forget_search(&self, id: u32) {
        let mut ui = self.ui.get_cloned();
        if let Err(e) = self.engine.store.forget_search(id) {
            ui.error = Some(format!("Couldn't remove the search: {e}"));
        }
        ui.saved.retain(|p| p.id != id);
        if let Some(s) = ui.search.as_mut().filter(|s| s.saved == Some(id)) {
            s.saved = None;
        }
        self.ui.set(ui);
    }

    /// Drop the Undo toast once its time is up, and close a *Read* item
    /// read to its end (called from the app's loop).
    pub fn tick(&self) {
        self.drain_chrome_acts();
        self.read_to_end();
        let ui = self.ui.get_cloned();
        let now = (self.now)();
        let undo = ui.undo.as_ref().is_some_and(|u| u.until < now);
        let note = ui.file_note.as_ref().is_some_and(|n| n.1 < now);
        if undo || note {
            let mut ui = ui;
            if undo {
                ui.undo = None;
            }
            if note {
                ui.file_note = None;
            }
            self.ui.set(ui);
        }
    }

    /// A *Read* item closes once its conversation has been open
    /// [`READ_SECS`] with the reader at its end (everything on screen, or
    /// scrolled to the bottom). Only where Mail draws the whole message: an
    /// HTML body in the doc-viewer doesn't say how far it was read.
    fn read_to_end(&self) {
        let ui = self.ui.get_cloned();
        let Some(r) = &ui.reading else { return };
        let Some((id, l)) = &r.later else { return };
        if l.kind != mail_store::later::kind::READ || r.framed.is_some() || (self.now)() - r.opened < READ_SECS {
            return;
        }
        let p = self.reader.get_cloned().physics;
        if p.y < p.max - 1.0 {
            return;
        }
        let id = *id;
        if let Err(e) = self.engine.later_done(id) {
            eprintln!("atrium-mail: Later: {e}");
            return;
        }
        let mut ui = self.ui.get_cloned();
        if let Some(r) = &mut ui.reading {
            r.later = None;
            r.version = next_version();
        }
        ui.file_note = Some(("Read: closed".into(), (self.now)() + 3));
        ui.gen += 1;
        ui.views = self.views(&self.engine.store.accounts().unwrap_or_default().iter().map(|a| a.0).collect::<Vec<_>>());
        self.ui.set(ui);
    }

    /// Undo the last list action, while it can be.
    pub fn undo(&self) -> bool {
        let mut ui = self.ui.get_cloned();
        let Some(u) = ui.undo.take() else { return false };
        if u.until < (self.now)() {
            self.ui.set(ui);
            return false;
        }
        if let Some(send) = u.send {
            // The message goes back into a compose window.
            match self.engine.undo_send(send) {
                Ok(Some(draft)) => {
                    let account = self.account_of(&draft.from.addr);
                    if let Some(account) = account {
                        let ids = self.engine.identities(account).unwrap_or_default();
                        let identity = ids.iter().position(|i| i.addr.eq_ignore_ascii_case(&draft.from.addr)).unwrap_or(0);
                        self.composes.borrow_mut().push((mail_engine::compose::Compose { account, draft, identity, notes: Vec::new(), original: None }, None));
                    }
                }
                Ok(None) => ui.error = Some("It has already gone".into()),
                Err(e) => ui.error = Some(format!("Couldn't undo: {e}")),
            }
            self.ui.set(ui);
            return true;
        }
        if let Err(e) = self.engine.undo(&u.ops) {
            ui.error = Some(format!("Couldn't undo: {e}"));
        }
        if let Some(id) = u.report {
            // Taken back and dropped: nothing to compose.
            if let Err(e) = self.engine.undo_send(id) {
                ui.error = Some(format!("Couldn't undo: {e}"));
            }
        }
        for id in &u.later {
            if let Err(e) = self.engine.later_undrop(*id) {
                ui.error = Some(format!("Couldn't undo: {e}"));
            }
        }
        if !u.later.is_empty() {
            ui.views = self.views(&self.engine.store.accounts().unwrap_or_default().iter().map(|a| a.0).collect::<Vec<_>>());
        }
        if let Some(s) = &mut ui.search {
            s.hits = self.engine.search(&mail_engine::search::parse(&s.query, false)).unwrap_or_default();
            ui.count = s.hits.len();
        } else if let Some(f) = ui.folder {
            ui.count = self.count_of(f, ui.conversations);
        }
        ui.gen += 1;
        self.ui.set(ui);
        true
    }

    /// Whether the window is drawn dark (a doc-viewer is told).
    pub fn is_dark(&self) -> bool {
        self.dark.get()
    }

    /// The account an address belongs to (one of its identities).
    fn account_of(&self, addr: &str) -> Option<AccountId> {
        let accounts = self.engine.store.accounts().ok()?;
        accounts
            .iter()
            .find(|(a, _)| self.engine.identities(*a).unwrap_or_default().iter().any(|i| i.addr.eq_ignore_ascii_case(addr)))
            .or(accounts.first())
            .map(|(a, _)| *a)
    }

    /// The account a new message comes from: the chosen folder's, else
    /// the first.
    fn current_account(&self) -> Option<AccountId> {
        let ui = self.ui.get_cloned();
        ui.folder.and_then(|f| self.engine.store.folder(f).ok()).map(|f| f.account).or_else(|| self.engine.store.accounts().ok()?.first().map(|a| a.0))
    }

    /// Open a compose window for a new message.
    pub fn write_new(&self) {
        let Some(a) = self.current_account() else { return };
        match self.engine.compose_new(a, 0) {
            Ok(c) => self.composes.borrow_mut().push((c, None)),
            Err(e) => self.set_error(e.to_string()),
        }
    }

    /// Reply, reply all or forward the message being read.
    pub fn reply(&self, kind: mail_compose::reply::Kind) {
        let ui = self.ui.get_cloned();
        let Some(m) = ui.reading.as_ref().and_then(|r| r.current().or(r.msgs.last())).map(|m| m.msg) else { return };
        match self.engine.compose_reply(m, kind) {
            Ok(c) => self.composes.borrow_mut().push((c, None)),
            Err(e) => self.set_error(e.to_string()),
        }
    }

    /// A button pressed on a new-mail notification (§12, tabula.md §5.5):
    /// Archive and Mark read happen with Undo in the window; Reply opens a
    /// compose window.
    pub fn notification_action(&self, msg: MsgId, action: &str) {
        use mail_engine::notify::Acted;
        match self.engine.notification_action(msg, action) {
            Ok(Acted::Done { ops, label }) => {
                let mut ui = self.ui.get_cloned();
                ui.undo = Some(Undo { ops, send: None, later: Vec::new(), report: None, label: label.into(), until: (self.now)() + mail_engine::UNDO_SECS });
                // The one being read leaves the reader once archived.
                if action == "archive" && ui.reading.as_ref().is_some_and(|r| r.msgs.iter().any(|m| m.msg == msg)) {
                    ui.reading = None;
                    ui.cursor = None;
                    ui.link = None;
                }
                self.ui.set(ui);
                self.refresh();
            }
            Ok(Acted::Reply(c)) => self.composes.borrow_mut().push((*c, None)),
            Ok(Acted::Nothing) => {}
            Err(e) => self.set_error(e.to_string()),
        }
    }

    /// A `mailto:` link from another app (Monstrator, on the document
    /// channel): a compose window filled from it, shown in full.
    pub fn mailto(&self, link: &str) {
        let Some(a) = self.current_account() else {
            self.set_error("Add an account to write mail".into());
            return;
        };
        match self.engine.compose_mailto(a, link) {
            Ok(c) => self.composes.borrow_mut().push((c, None)),
            Err(e) => self.set_error(format!("That link can't be written: {e}")),
        }
    }

    /// Open a stored draft again.
    pub fn open_draft(&self, account: AccountId, id: u64, draft: mail_compose::Draft) {
        let ids = self.engine.identities(account).unwrap_or_default();
        let identity = ids.iter().position(|i| i.addr.eq_ignore_ascii_case(&draft.from.addr)).unwrap_or(0);
        self.composes.borrow_mut().push((mail_engine::compose::Compose { account, draft, identity, notes: Vec::new(), original: None }, Some(id)));
    }

    /// How many compose windows wait to be opened.
    pub fn composes_waiting(&self) -> usize {
        self.drain_chrome_acts();
        self.composes.borrow().len()
    }

    /// Compose windows to open (the app opens a window for each).
    pub fn take_composes(&self) -> Vec<(mail_engine::compose::Compose, Option<u64>)> {
        self.drain_chrome_acts();
        std::mem::take(&mut *self.composes.borrow_mut())
    }

    /// A compose window sent its message: "Sending… Undo" for the undo
    /// window.
    pub fn sent(&self, send: u64, label: String) {
        let mut ui = self.ui.get_cloned();
        ui.undo = Some(Undo { ops: Vec::new(), send: Some(send), later: Vec::new(), report: None, label, until: (self.now)() + mail_engine::send::UNDO_SEND_SECS });
        self.ui.set(ui);
    }

    fn set_error(&self, e: String) {
        let mut ui = self.ui.get_cloned();
        ui.error = Some(e);
        self.ui.set(ui);
    }

    /// "Load pictures" for message `k` (and, with `always`, for its
    /// sender from now on: offered only when the sender is verified).
    pub fn load_pictures(&self, k: usize, always: bool) {
        let ui = self.ui.get_cloned();
        let Some(m) = ui.reading.as_ref().and_then(|r| r.msgs.get(k)).cloned() else { return };
        if !m.body.as_ref().is_some_and(|b| b.remote > 0 && !b.loading) {
            return;
        }
        if always && m.sender.check == Check::Verified {
            if let Err(e) = self.engine.store.write(|w| w.set_always_pictures(m.account, &m.from, true)) {
                eprintln!("atrium-mail: couldn't keep that choice: {e}");
            }
        }
        self.loads.borrow_mut().push(m.msg);
        self.change_reading(|r| {
            if let Some(b) = r.msgs.get_mut(k).and_then(|m| m.body.as_mut()) {
                b.loading = true;
            }
        });
    }

    /// The messages whose pictures are to be fetched now (each once).
    pub fn take_loads(&self) -> Vec<MsgId> {
        let mut v = std::mem::take(&mut *self.loads.borrow_mut());
        v.dedup();
        v
    }

    /// A fetch came back: keep what came whole and show it. The body is
    /// read again (a background's size is known now, so its document may
    /// have been converted again); the pictures that failed stay on the bar.
    pub fn pictures_loaded(&self, msg: MsgId, got: Vec<(String, Vec<u8>)>) {
        if let Err(e) = self.engine.keep_pictures(msg, got) {
            eprintln!("atrium-mail: keeping pictures: {e}");
        }
        let ui = self.ui.get_cloned();
        let Some(k) = ui.reading.as_ref().and_then(|r| r.msgs.iter().position(|m| m.msg == msg)) else { return };
        let mut body = self.body(msg);
        // Not again on its own: what failed waits for another press.
        if body.loading {
            self.loads.borrow_mut().retain(|m| *m != msg);
            body.loading = false;
        }
        self.change_reading(|r| {
            if let Some(m) = r.msgs.get_mut(k) {
                if let Some(old) = &m.body {
                    // Keep the same document (no new viewer) unless it changed.
                    if old.document.as_ref().map(|d| &d.0) == body.document.as_ref().map(|d| &d.0) {
                        body.document = old.document.clone();
                    }
                    body.show_quoted = old.show_quoted;
                    body.show_signature = old.show_signature;
                }
                m.body = Some(body);
            }
        });
    }

    /// A link pressed in a message (plain text, or the doc-viewer's
    /// `LinkActivated`): shown in the link bar, never opened from here
    /// (§7.6). An HTML link's visible text comes from the document the
    /// jail converted, so the bar can say when it names another site.
    pub fn link(&self, url: &str) {
        let text = self.framed().and_then(|(_, d, _)| d.0.links.iter().find(|(h, _)| h == url).map(|(_, t)| t.clone()));
        let keep = self.engine.prefs().keeps_scanning(self.persona.borrow().is_some());
        let bar = crate::links::bar_kept(url, text.as_deref(), keep, &self.engine.prefs().scanners);
        let mut ui = self.ui.get_cloned();
        ui.link = Some(LinkBar { bar, note: None });
        self.ui.set(ui);
    }

    /// *Open* (or Enter) on the bar: Mail's press, handed to Monstrator
    /// with its activation token at once, from a thread (Monstrator may
    /// show its sheet and wait for the person).
    pub fn open_link(&self, activation: Option<[u8; 16]>) {
        let mut ui = self.ui.get_cloned();
        let Some(l) = ui.link.as_mut() else { return };
        let Ok(b) = &l.bar else { return };
        let Some(token) = activation else {
            l.note = Some("Press Open to open this link.".into());
            self.ui.set(ui);
            return;
        };
        let (url, sock, out) = (b.open.clone(), self.monstrator.clone().as_ref().clone(), self.opened.clone());
        *out.lock().unwrap() = None;
        std::thread::spawn(move || {
            let r = match monstrator::open_link(&sock, &url, token, std::time::Duration::from_secs(120)) {
                Ok(r) => r,
                Err(e) => Err(format!("the link opener isn't reachable ({e})")),
            };
            *out.lock().unwrap() = Some(r);
        });
        l.note = Some("Opening…".into());
        self.ui.set(ui);
    }

    /// Monstrator answered *Open*: the bar closes, or says why not.
    pub fn poll_link(&self) {
        let Some(r) = self.opened.lock().unwrap().take() else { return };
        let mut ui = self.ui.get_cloned();
        match r {
            Ok(()) => ui.link = None,
            Err(why) => {
                if let Some(l) = ui.link.as_mut() {
                    l.note = Some(format!("Not opened: {why}"));
                }
            }
        }
        self.ui.set(ui);
    }

    /// *Copy*: the link that would open (peeled, without trackers).
    pub fn copy_link(&self) {
        let mut ui = self.ui.get_cloned();
        let Some(l) = ui.link.as_mut() else { return };
        let Ok(b) = &l.bar else { return };
        l.note = Some(match pergola::clipboard::copy_text(&b.open, false) {
            Ok(()) => "Copied".into(),
            Err(e) => format!("Couldn't copy: {e:?}"),
        });
        self.ui.set(ui);
    }

    pub fn close_link(&self) {
        let mut ui = self.ui.get_cloned();
        if ui.link.take().is_some() {
            self.ui.set(ui);
        }
    }

    /// j/k and the arrows move through the list and open as they go;
    /// with the link bar up, Enter opens its link (the key's `activation`
    /// is the press) and Escape closes it. Whether the key was Mail's.
    pub fn key(&self, ev: &Event, activation: Option<[u8; 16]>) -> bool {
        let Event::Key { kind, key, chars, modifiers } = ev else { return false };
        if *kind == KeyEventKind::Up {
            return false;
        }
        let is_ctrl_k = modifiers.ctrl && !modifiers.alt && !modifiers.meta && *key == Key::Char && chars.eq_ignore_ascii_case("k");
        let is_palette_shortcut = is_ctrl_k || palette_trigger_hit(ev);

        let ui = self.ui.get_cloned();
        if self.palette_state.is_open() || ui.palette.is_some() {
            if is_palette_shortcut {
                self.close_palette();
                return true;
            }
            let entries = self.chrome_palette_entries();
            if let Some(outcome) = self.palette_state.handle_key(ev, &entries) {
                if !self.palette_state.is_open() {
                    self.close_palette();
                } else {
                    let sel = self.palette_state.selected.get();
                    let mut u = self.ui.get_cloned();
                    if let Some(p) = &mut u.palette {
                        p.sel = sel;
                    }
                    self.ui.set(u);
                }
                if let Some(cmd) = outcome {
                    self.run_cmd(cmd);
                }
                return true;
            }
            match key {
                Key::Backspace => {
                    let mut ed = self.palette_state.query.get_cloned();
                    let _ = ed.key(*key, *modifiers, chars);
                    let text = ed.text().to_string();
                    self.palette_state.query.set(ed);
                    self.palette_state.selected.set(0);
                    let mut u = self.ui.get_cloned();
                    if let Some(p) = &mut u.palette {
                        p.query = text;
                        p.sel = 0;
                    }
                    self.ui.set(u);
                }
                Key::Char if !modifiers.ctrl && !modifiers.alt && !modifiers.meta => {
                    let mut ed = self.palette_state.query.get_cloned();
                    if ed.text().chars().count() < crate::palette::QUERY_MAX {
                        let clean: String = chars.chars().filter(|c| !c.is_control()).collect();
                        if !clean.is_empty() {
                            let _ = ed.insert(&clean);
                        }
                    }
                    let text = ed.text().to_string();
                    self.palette_state.query.set(ed);
                    self.palette_state.selected.set(0);
                    let mut u = self.ui.get_cloned();
                    if let Some(p) = &mut u.palette {
                        p.query = text;
                        p.sel = 0;
                    }
                    self.ui.set(u);
                }
                _ => {}
            }
            return true;
        }
        if is_palette_shortcut {
            self.open_palette();
            return true;
        }
        if ui.search.as_ref().is_some_and(|s| s.typing) {
            return self.search_key(key, *modifiers, chars);
        }
        if modifiers.ctrl && !modifiers.shift && !modifiers.alt && !modifiers.meta && *key == Key::Char && chars.eq_ignore_ascii_case("p") {
            return self.print_current();
        }
        if modifiers.ctrl || modifiers.alt || modifiers.meta {
            return false;
        }
        // Single keys off (§15.5): a letter or sign is no shortcut, except
        // inside the Later sheet, whose keys are its own.
        if *key == Key::Char && ui.later_sheet.is_none() && !self.engine.prefs().single_keys {
            return false;
        }
        if ui.later_sheet.is_some() {
            use mail_engine::later::When;
            if ui.later_noting {
                return self.later_note_key(key, chars);
            }
            match (key, chars.as_str()) {
                (Key::Char, "n") => self.later_noting(true),
                (Key::Escape, _) => self.close_later_sheet(),
                (Key::Enter, _) => self.later(When::Tomorrow),
                (Key::Char, c @ ("1" | "2" | "3" | "4" | "5")) => self.later(When::ALL[c.parse::<usize>().unwrap() - 1]),
                _ => return false,
            }
            return true;
        }
        if *key == Key::Escape && ui.side_open {
            self.close_side();
            return true;
        }
        if *key == Key::Escape && self.close_open_with() {
            return true;
        }
        if ui.link.is_some() {
            match key {
                Key::Enter => {
                    self.open_link(activation);
                    return true;
                }
                Key::Escape => {
                    self.close_link();
                    return true;
                }
                _ => {}
            }
        }
        match (key, chars.as_str()) {
            (Key::Char, "e") if ui.reading.is_some() => {
                self.act(mail_engine::Action::Archive);
                return true;
            }
            (Key::Char, "#") | (Key::Delete, _) if ui.reading.is_some() => {
                self.act(mail_engine::Action::Delete);
                return true;
            }
            (Key::Char, "!") if ui.reading.is_some() => {
                self.junk();
                return true;
            }
            (Key::Char, "z") => return self.undo(),
            (Key::Char, ",") => {
                self.ask_settings();
                return true;
            }
            (Key::Char, "g") => {
                self.get_mail();
                return true;
            }
            (Key::Char, "l") if ui.reading.is_some() => {
                self.ask_later();
                return true;
            }
            (Key::Char, "d") if ui.reading.is_some() => return self.later_done(),
            (Key::Char, "x") if ui.reading.is_some() => return self.later_drop(),
            (Key::Char, "u") if ui.reading.as_ref().is_some_and(|r| r.dropped.is_some()) => return self.later_restore(),
            (Key::Char, "/") => {
                self.start_search();
                return true;
            }
            // Narrow: Escape is Back, then ends a search.
            (Key::Escape, _) if ui.reading.is_some() && ui.link.is_none() && self.layout() == Layout::Narrow => return self.back(),
            (Key::Escape, _) if ui.search.is_some() && ui.link.is_none() => {
                self.end_search();
                return true;
            }
            (Key::Char, "c") => {
                self.write_new();
                return true;
            }
            (Key::Char, "r") if ui.reading.is_some() => {
                self.reply(mail_compose::reply::Kind::Reply);
                return true;
            }
            (Key::Char, "a") if ui.reading.is_some() => {
                self.reply(mail_compose::reply::Kind::ReplyAll);
                return true;
            }
            (Key::Char, "f") if ui.reading.is_some() => {
                self.reply(mail_compose::reply::Kind::Forward);
                return true;
            }
            _ => {}
        }
        if ui.count == 0 {
            return false;
        }
        let next = match (key, chars.as_str()) {
            (Key::Down, _) | (Key::Char, "j") => ui.cursor.map_or(0, |c| (c + 1).min(ui.count - 1)),
            (Key::Up, _) | (Key::Char, "k") => ui.cursor.map_or(0, |c| c.saturating_sub(1)),
            (Key::Home, _) => 0,
            (Key::End, _) => ui.count - 1,
            _ => return false,
        };
        // Section headers are passed over, in the direction moved.
        let down = ui.cursor.is_none() || !matches!((key, chars.as_str()), (Key::Up, _) | (Key::Char, "k") | (Key::End, _));
        let mut next = next;
        while self.header(next).is_some() {
            match (down, next) {
                (true, n) if n + 1 < ui.count => next = n + 1,
                (false, n) if n > 0 => next = n - 1,
                _ => return true,
            }
        }
        if ui.cursor != Some(next) {
            self.open(next);
            let (w, h) = self.size.get();
            let shown = (h - HEADER_BAR_H - STATUS_BAR_H - head_h() - self.chips_h.get()).max(row_h());
            if let Some(search) = ui.search.as_ref().filter(|s| s.hits.get(next).is_some_and(|hit| !hit.files.is_empty())) {
                let cols = file_columns(list_width(w));
                let first: usize = search.hits[..next].iter().map(|hit| hit.files.len()).sum();
                let count: usize = search.hits.iter().map(|hit| hit.files.len()).sum();
                VirtualList::reveal(&self.list, first / cols, count.div_ceil(cols), file_tile_h(), shown);
            } else {
                VirtualList::reveal(&self.list, next, ui.count, row_h(), shown);
            }
        }
        true
    }
}

impl Mail {
    // ── window sizes (§15.4) ─────────────────────────────────────────

    pub fn layout(&self) -> Layout {
        layout_for(self.size.get().0)
    }

    /// ≡: the places over the list, or away again.
    pub fn toggle_side(&self) {
        let mut ui = self.ui.get_cloned();
        ui.side_open = !ui.side_open;
        self.ui.set(ui);
    }

    pub fn close_side(&self) {
        let mut ui = self.ui.get_cloned();
        if ui.side_open {
            ui.side_open = false;
            self.ui.set(ui);
        }
    }

    /// Back from the reader to the list (narrow windows): the row stays
    /// chosen.
    pub fn back(&self) -> bool {
        let mut ui = self.ui.get_cloned();
        if ui.reading.is_none() {
            return false;
        }
        ui.reading = None;
        ui.link = None;
        ui.later_sheet = None;
        self.ui.set(ui);
        true
    }
}

impl Mail {
    // ── the command palette (§15.5) ──────────────────────────────────

    pub fn open_palette(&self) {
        self.palette_state.open();
        let mut ui = self.ui.get_cloned();
        ui.palette = Some(crate::palette::Palette::default());
        self.ui.set(ui);
    }

    pub fn close_palette(&self) {
        self.palette_state.close();
        let mut ui = self.ui.get_cloned();
        if ui.palette.take().is_some() {
            self.ui.set(ui);
        }
    }

    /// Everything the palette can do now, in a sensible order: what to do
    /// with the message being read, then writing and finding, then the
    /// list, then places to go.
    pub fn palette_entries(&self) -> Vec<crate::palette::Entry> {
        use crate::palette::{Cmd, Entry};
        let ui = self.ui.get_cloned();
        let mut v = Vec::new();
        let singles = self.engine.prefs().single_keys;
        let mut add = |label: String, key: &'static str, cmd: Cmd| v.push(Entry { label, key: if singles || key.chars().count() > 1 { key } else { "" }, cmd });
        if let Some(r) = &ui.reading {
            add("Reply".into(), "r", Cmd::Reply);
            add("Reply all".into(), "a", Cmd::ReplyAll);
            add("Forward".into(), "f", Cmd::Forward);
            if let Some(m) = r.current().or(r.msgs.last()).filter(|m| !m.from.is_empty()) {
                let who = if m.sender.name.is_empty() { m.from.clone() } else { m.sender.name.clone() };
                add(format!("Files from {who}"), "", Cmd::FilesFrom);
            }
            if r.msgs.len() > 1 && r.msgs.iter().any(|m| !m.open && !m.files.is_empty()) {
                add("Show this conversation's files".into(), "", Cmd::ShowFiles);
            }
            if r.folder.is_some() {
                add("Archive".into(), "e", Cmd::Archive);
                add("Delete".into(), "#", Cmd::Delete);
                add(if self.reading_junk() { "Not junk".into() } else { "Move to Junk".into() }, "!", Cmd::Junk);
                if !self.reading_junk() {
                    add("Report phishing".into(), "", Cmd::Phishing);
                }
            }
            add("Later…".into(), "l", Cmd::Later);
            if r.later.is_some() {
                add("Done (Later)".into(), "d", Cmd::Done);
                add("Drop (Later)".into(), "x", Cmd::Drop);
            }
            if r.dropped.is_some() {
                add("Restore (Later)".into(), "u", Cmd::Restore);
            }
            add("Print".into(), "Ctrl-P", Cmd::Print);
            if let Some(m) = r.current().or(r.msgs.last()) {
                for (i, rule) in self.engine.always_for(m.msg).iter().enumerate() {
                    add(format!("Always: {}", rule.words()), "", Cmd::Always(i as u16));
                }
            }
        }
        if ui.undo.is_some() {
            add(format!("Undo: {}", ui.undo.as_ref().map(|u| u.label.as_str()).unwrap_or_default()), "z", Cmd::Undo);
        }
        add("Write a message".into(), "c", Cmd::Write);
        add("Search".into(), "/", Cmd::Search);
        if ui.search.as_ref().is_some_and(|s| s.view.is_none() && s.server.is_none() && !s.query.trim().is_empty()) {
            add("Search the server".into(), "", Cmd::SearchServer);
        }
        add("Get mail".into(), "g", Cmd::GetMail);
        add("Settings".into(), ",", Cmd::Settings);
        if ui.folder.is_some() && ui.search.is_none() {
            add(if ui.conversations { "Show messages".into() } else { "Show conversations".into() }, "", Cmd::Conversations(!ui.conversations));
            for (bit, label) in mail_engine::quick::CHIPS {
                let on = ui.quick & bit != 0;
                add(format!("Filter: {label}{}", if on { " (off)" } else { "" }), "", Cmd::Quick(bit));
            }
            add(format!("Grouping: {}", ui.group.label()), "", Cmd::NextGroup);
            if ui.quick != 0 {
                add("Save filters as a folder".into(), "", Cmd::SaveFilters);
            }
        }
        if let Some(f) = ui.folder.filter(|_| ui.search.is_none()) {
            let name = ui.places.iter().find(|p| p.folder == f).map(|p| p.label.clone()).unwrap_or_default();
            add(format!("Export {name} as mbox"), "", Cmd::Export(crate::palette::Export::Folder));
            add(format!("Import an mbox file into {name}"), "", Cmd::Import);
        }
        if ui.search.as_ref().is_some_and(|s| !s.hits.is_empty()) {
            add("Export these results as mbox".into(), "", Cmd::Export(crate::palette::Export::Results));
        }
        add("Export all mail as mbox".into(), "", Cmd::Export(crate::palette::Export::Everything));
        for p in &ui.places {
            let label = match &p.account {
                Some(a) if ui.places.iter().filter(|x| x.label == p.label).count() > 1 => format!("Go to {} ({a})", p.label),
                _ => format!("Go to {}", p.label),
            };
            add(label, "", Cmd::Folder(p.folder));
        }
        for (lane, _) in &ui.views {
            add(format!("Go to {}", lane.label()), "", Cmd::View(*lane));
        }
        for sp in &ui.saved {
            add(format!("Go to {}", sp.name), "", Cmd::Saved(sp.id));
        }
        v
    }

    /// Entries formatted for [`atrium_chrome::CommandPalette`].
    pub fn chrome_palette_entries(&self) -> Vec<PaletteEntry<crate::palette::Cmd>> {
        use crate::palette::Cmd;
        self.palette_entries()
            .into_iter()
            .map(|e| {
                let cat = match e.cmd {
                    Cmd::Reply | Cmd::ReplyAll | Cmd::Forward | Cmd::Archive | Cmd::Delete | Cmd::Junk | Cmd::Phishing | Cmd::Later | Cmd::Done | Cmd::Drop | Cmd::Restore | Cmd::Print | Cmd::FilesFrom | Cmd::ShowFiles | Cmd::Always(_) => "Message",
                    Cmd::Folder(_) | Cmd::View(_) | Cmd::Saved(_) => "Go to",
                    Cmd::Conversations(_) | Cmd::Quick(_) | Cmd::NextGroup | Cmd::SaveFilters => "Filter",
                    Cmd::Export(_) | Cmd::Import => "Mailbox",
                    _ => "Mail",
                };
                let mut pe = PaletteEntry::new(e.label, e.cmd).category(cat);
                if !e.key.is_empty() {
                    pe = pe.shortcut(e.key);
                }
                pe
            })
            .collect()
    }

    /// The entries the palette shows for what is typed, at most
    /// [`crate::palette::SHOWN_MAX`].
    pub fn palette_shown(&self) -> Vec<crate::palette::Entry> {
        let q = if self.palette_state.is_open() {
            self.palette_state.query.get_cloned().text().to_string()
        } else {
            self.ui.get_cloned().palette.map(|p| p.query).unwrap_or_default()
        };
        let mut v = crate::palette::filter(&self.palette_entries(), &q);
        v.truncate(crate::palette::SHOWN_MAX);
        v
    }

    /// Do the shown entry `i` and close the palette.
    pub fn palette_run(&self, i: usize) -> bool {
        let Some(e) = self.palette_shown().into_iter().nth(i) else { return true };
        self.close_palette();
        self.run_cmd(e.cmd);
        true
    }

    fn act_cb(&self, act: MailChromeAct) -> impl Fn() + Send + Sync + 'static {
        let acts = self.chrome_acts.clone();
        move || {
            let mut q = acts.get_cloned();
            q.push(act.clone());
            acts.set(q);
        }
    }

    pub fn drain_chrome_acts(&self) {
        use mail_compose::reply::Kind;
        let pending = self.chrome_acts.get_cloned();
        if pending.is_empty() {
            return;
        }
        self.chrome_acts.set(Vec::new());
        for act in pending {
            match act {
                MailChromeAct::GetMail => self.get_mail(),
                MailChromeAct::Reply => self.reply(Kind::Reply),
                MailChromeAct::ReplyAll => self.reply(Kind::ReplyAll),
                MailChromeAct::Forward => self.reply(Kind::Forward),
                MailChromeAct::Archive => self.act(mail_engine::Action::Archive),
                MailChromeAct::Later => self.ask_later(),
                MailChromeAct::Junk => self.junk(),
                MailChromeAct::Delete => self.act(mail_engine::Action::Delete),
                MailChromeAct::Print => {
                    self.print_current();
                }
                MailChromeAct::Settings => self.ask_settings(),
                MailChromeAct::Write(activation) => {
                    *self.last_write_activation.borrow_mut() = activation;
                    self.close_side();
                    self.write_new();
                }
                MailChromeAct::OpenPalette => self.open_palette(),
            }
        }
    }

    pub fn run_cmd(&self, cmd: crate::palette::Cmd) {
        use crate::palette::Cmd;
        use mail_compose::reply::Kind;
        match cmd {
            Cmd::Write => self.write_new(),
            Cmd::Reply => self.reply(Kind::Reply),
            Cmd::ReplyAll => self.reply(Kind::ReplyAll),
            Cmd::Forward => self.reply(Kind::Forward),
            Cmd::Archive => self.act(mail_engine::Action::Archive),
            Cmd::Delete => self.act(mail_engine::Action::Delete),
            Cmd::Junk => self.junk(),
            Cmd::Phishing => self.act(mail_engine::Action::Phishing),
            Cmd::FilesFrom => self.files_from_sender(),
            Cmd::ShowFiles => self.show_files(),
            Cmd::Later => self.ask_later(),
            Cmd::Done => {
                self.later_done();
            }
            Cmd::Drop => {
                self.later_drop();
            }
            Cmd::Restore => {
                self.later_restore();
            }
            Cmd::Undo => {
                self.undo();
            }
            Cmd::Print => {
                self.print_current();
            }
            Cmd::Search => self.start_search(),
            Cmd::SearchServer => self.search_server(),
            Cmd::GetMail => self.get_mail(),
            Cmd::Settings => self.ask_settings(),
            Cmd::Conversations(on) => self.set_conversations(on),
            Cmd::Quick(bit) => self.toggle_quick(bit),
            Cmd::NextGroup => self.next_group(),
            Cmd::SaveFilters => self.save_filters(),
            Cmd::Folder(f) => {
                if self.ui.get_cloned().search.is_some() {
                    self.end_search();
                }
                self.choose_folder(f);
            }
            Cmd::View(lane) => self.show_view(lane),
            Cmd::Export(e) => self.export(e),
            Cmd::Import => self.import(),
            Cmd::Always(i) => self.always(i as usize),
            Cmd::Send | Cmd::SendLater | Cmd::Attach | Cmd::RichText(_) | Cmd::ShowBcc | Cmd::SaveDraft | Cmd::Discard => {}
            Cmd::Saved(id) => {
                let q = self.ui.get_cloned().saved.iter().find(|s| s.id == id).map(|s| s.query.clone());
                if let Some(q) = q {
                    self.search_for(&q, Some(id));
                }
            }
        }
    }
}

/// The line for a sender note (§7.5); a held message's screener line
/// already says it is new.
pub fn who_line(n: &mail_engine::contact::SenderNote, held: bool) -> Option<(String, bool)> {
    (!(held && *n == mail_engine::contact::SenderNote::FirstContact)).then(|| n.line())
}

/// One line of the reader.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A folded message: sender, preview, date.
    Folded(usize),
    /// An open message's sender line.
    From(usize),
    To(usize),
    RepliesTo(usize),
    /// A first contact or a look-alike sender (§7.5).
    Who(usize),
    /// "Signed by …" (§10.1).
    Smime(usize),
    /// "Signed with OpenPGP by …" (§10.2).
    Pgp(usize),
    Invitation(usize),
    /// A note (headers only, HTML only, couldn't open), one line of it.
    Note(String),
    /// "New since you last looked" (§11.1).
    New,
    /// One line of text: its quote depth and its spans (text, link).
    Text { depth: u8, spans: Vec<(String, Option<String>)> },
    /// "Show quoted text" / "Show signature" (`shown`: "Hide …").
    Fold { msg: usize, quoted: bool, shown: bool },
    /// An open HTML message that isn't the framed one: a button to show it there.
    ShowHtml(usize),
    /// "N pictures not loaded · Load pictures · Always for this sender" (§7.4).
    Pictures(usize),
    /// "From the list The Weekly · Unsubscribe", then Block (§11.3).
    List(usize),
    /// "New sender · Accept · Refuse" (the screener, §11.3).
    Screener(usize),
    /// "In Updates: a machine sent it · Always People · …" (E10).
    Lane(usize),
    /// "Sent to the address you made for shop.example" (§13.3).
    CameTo(usize),
    /// A card's title line, then each of its lines (§14.3).
    CardTitle(usize),
    CardLine(usize, usize),
    /// The conversation's Later item: what for, when, Done (§11.4).
    Later,
    /// "3 files in this conversation: …" and Show them (§8.1), when some
    /// are in folded messages.
    Files,
    /// Attachment `i` of message `msg`: icon, name, kind and size, and
    /// Quick look, Open, Save (§8.1).
    File { msg: usize, i: usize },
    VisualCopyNote { slides: bool },
    Gap,
}

/// The reader's lines for a column `w` wide.
pub fn lay_out(r: &Shown, w: f32) -> Vec<Item> {
    let mut out = Vec::new();
    if r.later.is_some() || r.dropped.is_some() {
        out.push(Item::Later);
        out.push(Item::Gap);
    }
    if r.msgs.len() > 1 && r.msgs.iter().any(|m| !m.open && !m.files.is_empty()) {
        out.push(Item::Files);
        out.push(Item::Gap);
    }
    let first_new = r.msgs.iter().position(|m| m.new).filter(|&k| k > 0);
    for (k, m) in r.msgs.iter().enumerate() {
        if Some(k) == first_new {
            out.push(Item::New);
        }
        if !m.open {
            out.push(Item::Folded(k));
            continue;
        }
        if k > 0 {
            out.push(Item::Gap);
        }
        out.push(Item::From(k));
        if !m.to.is_empty() {
            out.push(Item::To(k));
        }
        if m.who.is_some() {
            out.push(Item::Who(k));
        }
        if m.sender.replies_to.is_some() {
            out.push(Item::RepliesTo(k));
        }
        if m.smime.is_some() {
            out.push(Item::Smime(k));
        }
        if m.held {
            out.push(Item::Screener(k));
        }
        if m.list.is_some() {
            out.push(Item::List(k));
        }
        if m.came_to.is_some() {
            out.push(Item::CameTo(k));
        }
        if m.lane.is_some() && k + 1 == r.msgs.len() && !m.held {
            out.push(Item::Lane(k));
        }
        out.push(Item::Gap);
        let Some(b) = &m.body else { continue };
        if b.invitation { out.push(Item::Invitation(k)); }
        if b.pgp.is_some() {
            out.push(Item::Pgp(k));
            out.push(Item::Gap);
        }
        if let Some(c) = &b.card {
            out.push(Item::CardTitle(k));
            for i in 0..c.fields.len() {
                out.push(Item::CardLine(k, i));
            }
            out.push(Item::Gap);
        }
        for i in 0..b.files.len() {
            out.push(Item::File { msg: k, i });
        }
        if b.files.iter().any(|file| file.can_open && mail_engine::attachments::CopyKind::from_mime(file.mime).is_some_and(|k| k != mail_engine::attachments::CopyKind::Html)) {
            use mail_engine::attachments::CopyKind;
            let slides = b.files.iter().any(|f| f.can_open && matches!(CopyKind::from_mime(f.mime), Some(CopyKind::Pptx | CopyKind::Odp)));
            out.push(Item::VisualCopyNote { slides });
        }
        if !b.files.is_empty() {
            out.push(Item::Gap);
        }
        if b.remote > 0 && b.document.is_some() {
            out.push(Item::Pictures(k));
        }
        // The framed message's body is the doc-viewer's, under the list.
        if r.framed == Some(k) {
            continue;
        }
        if b.document.is_some() {
            out.push(Item::ShowHtml(k));
            continue;
        }
        if let Some(n) = &b.note {
            let st = sans(type_size::SM, Weight::Regular, Color::TRANSPARENT);
            for l in pergola::text::lines(n, &st, w) {
                out.push(Item::Note(l));
            }
        }
        if let Some(p) = &b.plain {
            let st = sans(type_size::MD, Weight::Regular, Color::TRANSPARENT);
            let sig = p.signature_from.unwrap_or(p.lines.len());
            let quoted = p.quoted_from.unwrap_or(sig).min(sig);
            for (i, line) in p.lines.iter().enumerate() {
                if i == quoted && quoted < sig {
                    out.push(Item::Fold { msg: k, quoted: true, shown: b.show_quoted });
                    if !b.show_quoted {
                        continue;
                    }
                }
                if i == sig {
                    out.push(Item::Fold { msg: k, quoted: false, shown: b.show_signature });
                }
                if (i >= quoted && i < sig && !b.show_quoted) || (i >= sig && !b.show_signature) {
                    continue;
                }
                wrap_line(line, w - line.depth as f32 * quote_w(), &st, &mut out);
            }
        }
    }
    out.push(Item::Gap);
    out
}

/// Break one line to `w`, keeping which parts are links.
fn wrap_line(line: &plain::Line, w: f32, st: &TextStyle, out: &mut Vec<Item>) {
    if line.text.trim().is_empty() {
        out.push(Item::Text { depth: line.depth, spans: Vec::new() });
        return;
    }
    let pieces = pergola::text::lines(&line.text, st, w.max(em(80.0)));
    let mut at = 0;
    for piece in pieces {
        let Some(off) = line.text[at..].find(piece.as_str()) else {
            out.push(Item::Text { depth: line.depth, spans: vec![(piece, None)] });
            continue;
        };
        let (s, e) = (at + off, at + off + piece.len());
        at = e;
        let mut spans = Vec::new();
        let mut cur = s;
        for (ls, le, url) in &line.links {
            let (a, b) = ((*ls).max(s), (*le).min(e));
            if a >= b {
                continue;
            }
            if a > cur {
                spans.push((line.text[cur..a].to_string(), None));
            }
            spans.push((line.text[a..b].to_string(), Some(url.clone())));
            cur = b;
        }
        if cur < e {
            spans.push((line.text[cur..e].to_string(), None));
        }
        out.push(Item::Text { depth: line.depth, spans });
    }
}

pub struct MailView {
    pub mail: Mail,
    /// The reader laid out: (version, width, lines).
    laid: Rc<RefCell<Option<(u64, u32, Rc<Vec<Item>>)>>>,
}

impl MailView {
    /// The view, with every cell on the app's `dirty` flag.
    pub fn new(engine: Rc<Engine>, dirty: std::sync::Arc<std::sync::atomic::AtomicBool>, size: (f32, f32), now: impl Fn() -> i64 + 'static) -> MailView {
        let palette_state = CommandPaletteState::with_dirty(dirty.clone());
        let ui = Mutable::with_dirty(Ui::default(), dirty);
        let mail = Mail {
            engine,
            palette_state,
            view_tab: ui.sibling(0),
            chrome_acts: ui.sibling(Vec::new()),
            last_write_activation: Rc::default(),
            list: ui.sibling(ScrollState::default()),
            reader: ui.sibling(ScrollState::default()),
            look_scroll: ui.sibling(ScrollState::default()),
            thumbnails: ui.sibling(VecDeque::new()),
            visible_pictures: Rc::default(),
            size: ui.sibling(size),
            ui,
            pages: Rc::default(),
            filtered: Rc::default(),
            grouped: Rc::default(),
            chips_h: Rc::default(),
            now: Rc::new(now),
            dark: Rc::default(),
            invitation_ask: Rc::default(),
            loads: Rc::default(),
            opened: Default::default(),
            monstrator: Rc::new(monstrator::socket()),
            persona: Rc::default(),
            composes: Rc::default(),
            asks: Rc::default(),
            print: Rc::default(),
            export: Rc::default(),
            import: Rc::default(),
            find: Rc::new(RefCell::new(pergola::text_edit::TextEdit::new(""))),
            unsubs: Rc::default(),
            server_ask: Rc::default(),
            unwrapper: Rc::default(),
            oaep_unwrapper: Rc::default(),
            oaep_certificates: Rc::default(),
            settings_asked: Rc::default(),
            get_asked: Rc::default(),
        };
        mail.refresh();
        MailView { mail, laid: Rc::default() }
    }
}

fn sans(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

/// One line of text whose middle is at `cy`.
fn text(ctx: &mut Ctx, x: f32, cy: f32, s: &str, size: f32, weight: Weight, color: Color) -> pergola::NodeId {
    let h = em(size) * 1.5;
    ctx.add(Node::Text { rect: Rect::new(x, cy - h / 2.0, 0.0, h), content: s.into(), style: sans(size, weight, color) })
}

fn width(s: &str, size: f32, weight: Weight) -> f32 {
    Node::measure_text(s, &sans(size, weight, Color::TRANSPARENT)).w
}

/// `s` cut with "…" to fit `max` (in the sans face).
pub fn fit_text(s: &str, size: f32, weight: Weight, max: f32) -> String {
    fit(s, size, weight, max)
}

/// `s` cut with "…" to fit `max`.
fn fit(s: &str, size: f32, weight: Weight, max: f32) -> String {
    let s = s.replace(['\r', '\n', '\t'], " ");
    if max <= 0.0 {
        return String::new();
    }
    if width(&s, size, weight) <= max {
        return s;
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut lo, mut hi) = (0, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let t: String = chars[..mid].iter().collect::<String>() + "…";
        if width(&t, size, weight) <= max { lo = mid } else { hi = mid - 1 }
    }
    chars[..lo].iter().collect::<String>() + "…"
}

fn rect(ctx: &mut Ctx, r: Rect, fill: Color) {
    ctx.add(Node::Rect { rect: r, fill, radius: 0.0 });
}

/// A pressable area with its hover; children follow until `ctx.pop()`.
fn area(ctx: &mut Ctx, r: Rect, fill: Color, on: impl Fn() + 'static) {
    let id = ctx.push(Node::Rect { rect: r, fill, radius: 5.0 });
    if ctx.is_hovered(id) || ctx.is_pressed(id) {
        let c = if ctx.is_pressed(id) { ctx.theme.state_pressed() } else if fill == Color::TRANSPARENT { ctx.theme.state_hover() } else { fill };
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
            *fill = c;
        }
    }
    ctx.on_click(id, on);
}

/// A row of a virtual list: a free stack `w` x `h`; children follow until `ctx.pop()`.
fn row(ctx: &mut Ctx, w: f32, h: f32) {
    let r = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, w, h), 0.0));
    ctx.set_flex(r, FlexStyle { free: true, ..FlexStyle::default() });
}

impl View for MailView {
    fn render(&self, ctx: &mut Ctx) {
        self.mail.drain_chrome_acts();
        let ui = self.mail.ui.get_cloned();
        let (w, h) = self.mail.size.get();
        let t = ctx.theme;
        self.mail.dark.set(t.mode == pergola::theme::Mode::Dark);
        self.mail.visible_pictures.borrow_mut().clear();
        ctx.min_size(pergola::geom::Size::new(em(320.0), HEADER_BAR_H + STATUS_BAR_H + head_h() + 4.0 * row_h()));
        rect(ctx, Rect::new(0.0, 0.0, w, h), t.bg_canvas());

        // Unified Atrium HeaderBar (38 px) across top of workspace.
        self.header_bar(ctx, &ui, w);

        let y0 = HEADER_BAR_H;
        let y1 = (h - STATUS_BAR_H).max(y0);
        let body_h = (y1 - y0).max(0.0);

        let typing = ui.search.as_ref().is_some_and(|s| s.typing);
        let send_status = ui.search.as_ref().is_some_and(|s| s.view == Some(Lane::SendStatus));
        match layout_for(w) {
            Layout::Wide => {
                // The places and the list keep their widths; the reader
                // takes the rest.
                let side = side_w().min(w * 0.22);
                let list = if send_status { w - side } else { list_width(w) };
                self.places(ctx, &ui, side, y0, body_h);
                self.list(ctx, &ui, side, list, y0, body_h, false);
                if !send_status {
                    self.reader(ctx, &ui, side + list, w - side - list, y0, body_h, false);
                }
            }
            Layout::Medium => {
                let rail = rail_w();
                let list = if send_status { w - rail } else { list_width(w) };
                self.rail(ctx, &ui, rail, y0, body_h);
                self.list(ctx, &ui, rail, list, y0, body_h, false);
                if !send_status {
                    self.reader(ctx, &ui, rail + list, w - rail - list, y0, body_h, false);
                }
                if ui.side_open || typing {
                    self.places(ctx, &ui, side_w(), y0, body_h);
                }
            }
            Layout::Narrow => {
                if ui.reading.is_some() {
                    self.reader(ctx, &ui, 0.0, w, y0, body_h, true);
                } else {
                    self.list(ctx, &ui, 0.0, w, y0, body_h, true);
                }
                if ui.side_open || typing {
                    self.places(ctx, &ui, side_w().min(w - em(48.0)), y0, body_h);
                }
            }
        }

        // Quiet Atrium StatusBar (28 px) at bottom of window.
        self.status_bar(ctx, &ui, w, y1);

        // Unified Atrium CommandPalette overlay (Ctrl+K & Ctrl+Shift+P).
        if self.mail.palette_state.is_open() {
            let entries = self.mail.chrome_palette_entries();
            let m_pick = self.mail.clone();
            let m_close = self.mail.clone();
            CommandPalette::new(
                self.mail.palette_state.clone(),
                &entries,
                w,
                h,
                move |cmd| {
                    m_pick.close_palette();
                    m_pick.run_cmd(cmd);
                },
            )
            .placeholder("Type a command or a place")
            .on_close(move || m_close.close_palette())
            .render(ctx);
        }
        if ui.saving {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICK_SLOT);
        }
    }
}

/// A folder's icon on the sidebar and folded rail: standard folder roles get
/// verified Phosphor glyphs; custom user folders keep their short name on the rail.
pub fn rail_icon(role: Role) -> Option<char> {
    Some(match role {
        Role::Inbox => phosphor::TRAY,
        Role::Sent => phosphor::PAPER_PLANE_TILT,
        Role::Drafts => phosphor::NOTE_PENCIL,
        Role::Archive => phosphor::ARCHIVE,
        Role::Junk => phosphor::WARNING_OCTAGON,
        Role::Trash => phosphor::TRASH_SIMPLE,
        Role::All => phosphor::STACK_SIMPLE,
        Role::Flagged => phosphor::STAR,
        Role::Other => return None,
    })
}

/// Phosphor icon for a quick-filter chip bit.
fn chip_icon(bit: u16) -> char {
    use mail_engine::quick;
    match bit {
        quick::UNREAD => phosphor::ENVELOPE,
        quick::TO_ME => phosphor::ENVELOPE_SIMPLE,
        quick::FROM_PEOPLE => phosphor::USERS,
        quick::VIPS => phosphor::STAR,
        quick::ATTACHMENT => phosphor::PAPERCLIP,
        quick::FLAGGED => phosphor::FLAG,
        quick::NEEDS_REPLY => phosphor::ARROW_BEND_UP_LEFT,
        quick::BACK => phosphor::CLOCK_COUNTDOWN,
        _ => phosphor::FUNNEL_SIMPLE,
    }
}

pub fn short_name(label: &str) -> String {
    let words: Vec<&str> = label.split_whitespace().collect();
    if words.len() >= 2 {
        words.iter().take(2).filter_map(|w| w.chars().next()).flat_map(char::to_uppercase).collect()
    } else {
        let mut c = label.chars();
        c.next().map(|f| f.to_uppercase().chain(c.next()).collect()).unwrap_or_default()
    }
}

impl MailView {
    /// Unified Atrium `HeaderBar` (`38 px`): `AppMark` + persona/folder title +
    /// `QuickAccessBar` (Phosphor icon reader & mail actions) + centered
    /// `CapsuleTabs` (`Conversations` | `Messages`) + `Search…` Command Palette
    /// trigger + Settings gear + single `PrimaryCta` (`Write`).
    fn header_bar(&self, ctx: &mut Ctx, ui: &Ui, w: f32) {
        let singles = self.mail.engine.prefs().single_keys;
        let tip = |label: &str, k: &str| -> String {
            if singles && !k.is_empty() {
                format!("{label}  {k}")
            } else {
                label.to_string()
            }
        };
        let has_reading = ui.reading.is_some();
        let can_folder_act = ui.reading.as_ref().is_some_and(|r| r.folder.is_some());
        let is_junk = self.mail.reading_junk();
        let layout = layout_for(w);

        let folder_title = match &ui.search {
            Some(Search { view: Some(v), .. }) => v.label().to_string(),
            Some(s) => s
                .saved
                .and_then(|id| ui.saved.iter().find(|p| p.id == id))
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "Search".into()),
            None => ui
                .places
                .iter()
                .find(|p| Some(p.folder) == ui.folder)
                .map(|p| p.label.clone())
                .unwrap_or_else(|| "Atrium Mail".into()),
        };
        let header_title = match self.mail.persona.borrow().as_deref() {
            Some(p) if !p.is_empty() => format!("{p} · {folder_title}"),
            _ => folder_title,
        };

        let mut qa = QuickAccessBar::new().action(QuickAction::new(
            "Get mail",
            phosphor::ARROWS_CLOCKWISE,
            tip("Get mail", "g"),
            self.mail.act_cb(MailChromeAct::GetMail),
        ));
        if layout == Layout::Narrow {
            qa = qa
                .action(
                    QuickAction::new(
                        "Reply",
                        phosphor::ARROW_BEND_UP_LEFT,
                        tip("Reply", "r"),
                        self.mail.act_cb(MailChromeAct::Reply),
                    )
                    .enabled(has_reading),
                )
                .action(
                    QuickAction::new(
                        "Archive",
                        phosphor::ARCHIVE,
                        tip("Archive", "e"),
                        self.mail.act_cb(MailChromeAct::Archive),
                    )
                    .enabled(can_folder_act),
                )
                .action(
                    QuickAction::new(
                        "Delete",
                        phosphor::TRASH,
                        tip("Delete", "#"),
                        self.mail.act_cb(MailChromeAct::Delete),
                    )
                    .enabled(can_folder_act),
                );
        } else {
            qa = qa
                .action(
                    QuickAction::new(
                        "Reply",
                        phosphor::ARROW_BEND_UP_LEFT,
                        tip("Reply", "r"),
                        self.mail.act_cb(MailChromeAct::Reply),
                    )
                    .enabled(has_reading),
                )
                .action(
                    QuickAction::new(
                        "Reply all",
                        phosphor::ARROW_BEND_DOUBLE_UP_LEFT,
                        tip("Reply all", "a"),
                        self.mail.act_cb(MailChromeAct::ReplyAll),
                    )
                    .enabled(has_reading),
                )
                .action(
                    QuickAction::new(
                        "Forward",
                        phosphor::ARROW_BEND_UP_RIGHT,
                        tip("Forward", "f"),
                        self.mail.act_cb(MailChromeAct::Forward),
                    )
                    .enabled(has_reading),
                )
                .action(
                    QuickAction::new(
                        "Archive",
                        phosphor::ARCHIVE,
                        tip("Archive", "e"),
                        self.mail.act_cb(MailChromeAct::Archive),
                    )
                    .enabled(can_folder_act),
                )
                .action(
                    QuickAction::new(
                        "Later",
                        phosphor::CLOCK_COUNTDOWN,
                        tip("Later…", "l"),
                        self.mail.act_cb(MailChromeAct::Later),
                    )
                    .enabled(has_reading),
                )
                .action(
                    QuickAction::new(
                        if is_junk { "Not junk" } else { "Junk" },
                        phosphor::SHIELD_WARNING,
                        tip(if is_junk { "Not junk" } else { "Junk" }, "!"),
                        self.mail.act_cb(MailChromeAct::Junk),
                    )
                    .enabled(can_folder_act),
                )
                .action(
                    QuickAction::new(
                        "Delete",
                        phosphor::TRASH,
                        tip("Delete", "#"),
                        self.mail.act_cb(MailChromeAct::Delete),
                    )
                    .enabled(can_folder_act),
                )
                .action(
                    QuickAction::new(
                        "Print",
                        phosphor::PRINTER,
                        "Print…  Ctrl+P",
                        self.mail.act_cb(MailChromeAct::Print),
                    )
                    .enabled(has_reading),
                );
        }

        let acts_write = self.mail.chrome_acts.clone();
        let write_cta = PrimaryCta::new("Write", Some(phosphor::NOTE_PENCIL), move || {
            let mut q = acts_write.get_cloned();
            q.push(MailChromeAct::Write(pergola::clipboard::current_activation()));
            acts_write.set(q);
        })
        .tooltip(tip("Write a new message", "c"));

        let mut bar = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::ENVELOPE, "Atrium Mail"))
            .title(header_title, false)
            .quick_access(qa)
            .on_command_palette(self.mail.act_cb(MailChromeAct::OpenPalette))
            .right_action(QuickAction::new(
                "Settings",
                phosphor::GEAR,
                tip("Settings", ","),
                self.mail.act_cb(MailChromeAct::Settings),
            ))
            .primary_cta(write_cta);

        if ui.folder.is_some() && ui.search.is_none() && layout != Layout::Narrow {
            let want_tab = if ui.conversations { 0 } else { 1 };
            if self.mail.view_tab.get() != want_tab {
                self.mail.view_tab.set(want_tab);
            }
            let m_tab = self.mail.clone();
            bar = bar
                .capsule_tabs(
                    self.mail.view_tab.clone(),
                    vec![
                        CapsuleTab::new("Conversations").icon(phosphor::CHATS),
                        CapsuleTab::new("Messages").icon(phosphor::ENVELOPE_OPEN),
                    ],
                )
                .on_tab_change(move |idx| m_tab.set_conversations(idx == 0));
        }
        bar.render(ctx);
    }

    /// Quiet Atrium `StatusBar` (`28 px`) at the bottom: folder counts,
    /// sync / at-rest status, and undo toast action cleanly integrated.
    fn status_bar(&self, ctx: &mut Ctx, ui: &Ui, w: f32, y: f32) {
        let now = (self.mail.now)();
        let singles = self.mail.engine.prefs().single_keys;
        let right = if let Some((line, _)) = ui.at_rest {
            line.to_string()
        } else if let Some(p) = self.mail.persona.borrow().as_deref() {
            format!("{p} · Encrypted at rest")
        } else {
            "Encrypted at rest · Ready".to_string()
        };

        let mut sb = StatusBar::new(Rect::new(0.0, y, w, STATUS_BAR_H)).right_text(right);

        if let Some(u) = ui.undo.as_ref().filter(|u| u.until >= now) {
            let label = u.label.clone();
            let show_z = singles;
            let m = self.mail.clone();
            sb = sb.left_slot(move |ctx, slot| {
                let t = ctx.theme;
                let cy = slot.y() + slot.h() / 2.0;
                let undo_lbl = "Undo";
                let z = if show_z { "z" } else { "" };
                let uw = width(undo_lbl, type_size::XS, Weight::Semibold)
                    + if show_z { width(z, type_size::XS, Weight::Regular) + em(8.0) } else { 0.0 }
                    + em(16.0);
                let max_lw = (slot.w() - uw - em(16.0)).max(24.0);
                let shown = fit(&label, type_size::XS, Weight::Medium, max_lw);
                let lw = width(&shown, type_size::XS, Weight::Medium);
                text(ctx, slot.x(), cy, &shown, type_size::XS, Weight::Medium, t.text_primary());
                let ux = slot.x() + lw + em(10.0);
                let bh = 20.0;
                let ur = Rect::new(ux, cy - bh / 2.0, uw, bh);
                let edge = ctx.push(Node::Rect { rect: ur, fill: t.accent_mark(), radius: radius::XS });
                let fill = if ctx.is_pressed(edge) {
                    t.state_pressed().over(t.accent_bg())
                } else if ctx.is_hovered(edge) {
                    t.state_hover().over(t.accent_bg())
                } else {
                    t.accent_bg()
                };
                ctx.add(Node::Rect {
                    rect: Rect::new(ur.x() + stroke::DEFAULT, ur.y() + stroke::DEFAULT, (ur.w() - 2.0 * stroke::DEFAULT).max(1.0), (ur.h() - 2.0 * stroke::DEFAULT).max(1.0)),
                    fill,
                    radius: (radius::XS - stroke::DEFAULT).max(0.0),
                });
                let mm = m.clone();
                ctx.on_click(edge, move || {
                    mm.undo();
                });
                text(ctx, ux + em(8.0), cy, undo_lbl, type_size::XS, Weight::Semibold, t.accent_fg());
                if show_z {
                    text(ctx, ux + uw - em(8.0) - width(z, type_size::XS, Weight::Regular), cy, z, type_size::XS, Weight::Regular, t.accent_fg());
                }
                ctx.pop();
            });
        } else if let Some((note, _)) = ui.file_note.as_ref().filter(|(_, until)| *until >= now) {
            sb = sb.status_text(note.clone());
        } else {
            let summary = match &ui.search {
                Some(Search { view: Some(v), .. }) => {
                    format!("{} · {} {}", v.label(), ui.count, if ui.count == 1 { "item" } else { "items" })
                }
                Some(s) => {
                    format!("Search · {} {}", s.hits.len(), if s.hits.len() == 1 { "result" } else { "results" })
                }
                None => {
                    let place = ui.places.iter().find(|p| Some(p.folder) == ui.folder);
                    let name = place.map(|p| p.label.as_str()).unwrap_or("Mail");
                    let unread = place.map(|p| p.count).unwrap_or(0);
                    let unit = if ui.conversations {
                        if ui.count == 1 { "conversation" } else { "conversations" }
                    } else if ui.count == 1 {
                        "message"
                    } else {
                        "messages"
                    };
                    if unread > 0 {
                        format!("{name} · {} {unit} · {unread} unread", ui.count)
                    } else {
                        format!("{name} · {} {unit}", ui.count)
                    }
                }
            };
            sb = sb.status_text(summary);
        }
        sb.render(ctx);
    }

    /// The folded sidebar (§15.4): ≡ for the places in full, Write, Search,
    /// then each place by its icon (or its short name for the person's own
    /// folders), unread ones marked.
    fn rail(&self, ctx: &mut Ctx, ui: &Ui, w: f32, y0: f32, h: f32) {
        let t = ctx.theme;
        rect(ctx, Rect::new(0.0, y0, w, h), t.bg_surface());
        rect(ctx, Rect::new(w - 1.0, y0, 1.0, h), t.border_default());
        let b = em(36.0);
        let bx = (w - b) / 2.0;
        let button = |ctx: &mut Ctx, y: f32, label: &str, fill: Color, color: Color, sel: bool, on: Box<dyn Fn()>| {
            area(ctx, Rect::new(bx, y, b, b), if sel { t.selection_bg() } else { fill }, on);
            text(ctx, bx + (b - width(label, type_size::SM, Weight::Medium)) / 2.0, y + b / 2.0, label, type_size::SM, Weight::Medium, color);
            ctx.pop();
        };
        let m = self.mail.clone();
        let gs = pergola::theme::icon::MD;
        let ry = y0 + (head_h() - b) / 2.0;
        area(ctx, Rect::new(bx, ry, b, b), if ui.side_open { t.selection_bg() } else { Color::TRANSPARENT }, move || m.toggle_side());
        pergola::widgets::Glyph::new(phosphor::LIST).size(gs).color(t.text_primary()).at(bx + (b - em(gs)) / 2.0, ry + b / 2.0 - em(gs) * 0.75).emit(ctx);
        ctx.pop();
        let mut y = y0 + head_h();
        let m = self.mail.clone();
        area(ctx, Rect::new(bx, y, b, b), Color::TRANSPARENT, move || m.write_new());
        pergola::widgets::Glyph::new(phosphor::NOTE_PENCIL).size(gs).color(t.accent_fg()).at(bx + (b - em(gs)) / 2.0, y + b / 2.0 - em(gs) * 0.75).emit(ctx);
        ctx.pop();
        y += b + em(6.0);
        let m = self.mail.clone();
        let searching = ui.search.as_ref().is_some_and(|s| s.view.is_none());
        button(ctx, y, "/", Color::TRANSPARENT, t.text_secondary(), searching, Box::new(move || m.start_search()));
        y += b + em(10.0);
        let y_end = y0 + h;
        for p in &ui.places {
            if y + b > y_end {
                break;
            }
            let sel = ui.folder == Some(p.folder) && ui.search.is_none();
            let (m, f) = (self.mail.clone(), p.folder);
            let color = if sel { t.accent_fg() } else { t.text_secondary() };
            match rail_icon(p.role) {
                Some(g) => {
                    area(ctx, Rect::new(bx, y, b, b), if sel { t.accent_bg() } else { Color::TRANSPARENT }, move || m.choose_folder(f));
                    let gs = pergola::theme::icon::MD;
                    pergola::widgets::Glyph::new(g).size(gs).color(color).at(bx + (b - em(gs)) / 2.0, y + b / 2.0 - em(gs) * 0.75).emit(ctx);
                    ctx.pop();
                }
                None => button(ctx, y, &short_name(&p.label), if sel { t.accent_bg() } else { Color::TRANSPARENT }, color, false, Box::new(move || m.choose_folder(f))),
            }
            if p.count > 0 {
                ctx.add(Node::Rect { rect: Rect::new(bx + b - em(9.0), y + em(3.0), em(6.0), em(6.0)), fill: t.accent_mark(), radius: em(3.0) });
            }
            y += b + em(2.0);
        }
    }

    fn places(&self, ctx: &mut Ctx, ui: &Ui, w: f32, y0: f32, h: f32) {
        let t = ctx.theme;
        let y_end = y0 + h;
        rect(ctx, Rect::new(0.0, y0, w, h), t.bg_surface());
        rect(ctx, Rect::new(w - 1.0, y0, 1.0, h), t.border_default());
        let mut y = y0 + em(6.0);
        self.search_box(ctx, ui, w, y);
        y += search_h();
        for p in &ui.places {
            if let Some(a) = &p.account {
                y += em(8.0);
                text(ctx, 16.0, y + em(10.0), &fit(&a.to_uppercase(), type_size::XS, Weight::Semibold, w - 32.0), type_size::XS, Weight::Semibold, t.text_secondary());
                y += em(20.0);
            }
            let sel = ui.folder == Some(p.folder) && ui.search.is_none();
            let (m, f) = (self.mail.clone(), p.folder);
            area(ctx, Rect::new(8.0, y + 1.0, w - 16.0, place_h() - 2.0), if sel { t.accent_bg() } else { Color::TRANSPARENT }, move || {
                m.close_side();
                m.choose_folder(f);
            });
            let n = if p.count > 0 { p.count.to_string() } else { String::new() };
            let nw = width(&n, type_size::SM, Weight::Semibold);
            let wt = if sel { Weight::Semibold } else { Weight::Regular };
            let fg = if sel { t.accent_fg() } else { t.text_primary() };
            let mut lx = 18.0;
            if let Some(g) = rail_icon(p.role) {
                let ic_col = if sel { t.accent_fg() } else { t.text_secondary() };
                pergola::widgets::Glyph::new(g).size(14.0).color(ic_col).at(lx, y + place_h() / 2.0 - 7.0).emit(ctx);
                lx += 20.0;
            }
            text(ctx, lx, y + place_h() / 2.0, &fit(&p.label, type_size::SM, wt, (w - lx - 22.0 - nw).max(20.0)), type_size::SM, wt, fg);
            text(ctx, w - 20.0 - nw, y + place_h() / 2.0, &n, type_size::SM, Weight::Semibold, fg);
            ctx.pop();
            y += place_h();
            if y > y_end {
                break;
            }
        }
        if ui.places.is_empty() {
            text(ctx, 16.0, y + em(16.0), "No accounts yet", type_size::SM, Weight::Regular, t.text_secondary());
            let m = self.mail.clone();
            let aw = width("Add an account…", type_size::SM, Weight::Medium) + em(16.0);
            area(ctx, Rect::new(8.0, y + em(32.0), aw, place_h() - 2.0), Color::TRANSPARENT, move || m.ask_settings());
            text(ctx, 16.0, y + em(32.0) + place_h() / 2.0, "Add an account…", type_size::SM, Weight::Medium, t.accent_fg());
            ctx.pop();
            y += em(32.0) + place_h();
        }
        // Views (§15.2): the newsletter lane, the screener's.
        if !ui.views.is_empty() && y < y_end {
            y += em(8.0);
            text(ctx, 16.0, y + em(10.0), "VIEWS", type_size::XS, Weight::Semibold, t.text_secondary());
            y += em(20.0);
            for &(lane, n) in &ui.views {
                let sel = ui.search.as_ref().is_some_and(|s| s.view == Some(lane));
                let m = self.mail.clone();
                area(ctx, Rect::new(8.0, y + 1.0, w - 16.0, place_h() - 2.0), if sel { t.accent_bg() } else { Color::TRANSPARENT }, move || {
                    m.close_side();
                    m.show_view(lane);
                });
                let wt = if sel { Weight::Semibold } else { Weight::Regular };
                let fg = if sel { t.accent_fg() } else { t.text_primary() };
                let n = if n > 0 { n.to_string() } else { String::new() };
                let nw = width(&n, type_size::SM, Weight::Semibold);
                text(ctx, 20.0, y + place_h() / 2.0, &fit(lane.label(), type_size::SM, wt, w - 48.0 - nw), type_size::SM, wt, fg);
                // Overdue Later items are marked (§15.2).
                let nc = if lane == Lane::Later && ui.overdue > 0 { t.danger_fg() } else { fg };
                text(ctx, w - 20.0 - nw, y + place_h() / 2.0, &n, type_size::SM, Weight::Semibold, nc);
                ctx.pop();
                y += place_h();
            }
        }
        // Saved searches (smart folders, §11.2) under the folders.
        if !ui.saved.is_empty() && y < y_end {
            y += em(8.0);
            text(ctx, 16.0, y + em(10.0), "SAVED SEARCHES", type_size::XS, Weight::Semibold, t.text_secondary());
            y += em(20.0);
            for p in &ui.saved {
                let sel = ui.search.as_ref().is_some_and(|s| s.saved == Some(p.id));
                let (m, q, id) = (self.mail.clone(), p.query.clone(), p.id);
                area(ctx, Rect::new(8.0, y + 1.0, w - 16.0, place_h() - 2.0), if sel { t.accent_bg() } else { Color::TRANSPARENT }, move || {
                    m.close_side();
                    m.search_for(&q, Some(id));
                });
                let wt = if sel { Weight::Semibold } else { Weight::Regular };
                let fg = if sel { t.accent_fg() } else { t.text_primary() };
                text(ctx, 20.0, y + place_h() / 2.0, &fit(&p.name, type_size::SM, wt, w - 40.0), type_size::SM, wt, fg);
                ctx.pop();
                y += place_h();
                if y > y_end {
                    break;
                }
            }
        }
        // Settings (,), kept at the foot of the sidebar above StatusBar.
        {
            let fy = y_end - place_h() - 8.0;
            let send_top = if ui.send_status_visible { fy - place_h() } else { fy };
            let foot_top = if ui.at_rest.is_some() { send_top - place_h() } else { send_top };
            rect(ctx, Rect::new(0.0, foot_top - 8.0, w - 1.0, (y_end - foot_top + 8.0).max(0.0)), t.bg_surface());
            if let Some((line, refused)) = ui.at_rest {
                let c = if refused { t.danger_fg() } else { t.text_secondary() };
                text(ctx, 20.0, foot_top + place_h() / 2.0, &fit(line, type_size::XS, Weight::Regular, w - 40.0), type_size::XS, Weight::Regular, c);
            }
            if ui.send_status_visible {
                let lane = Lane::SendStatus;
                let selected = ui.search.as_ref().is_some_and(|s| s.view == Some(lane));
                let fill = if selected { t.accent_bg() } else { Color::TRANSPARENT };
                let m = self.mail.clone();
                area(ctx, Rect::new(8.0, send_top, w - 16.0, place_h()), fill, move || {
                    m.close_side();
                    m.show_view(lane);
                });
                text(ctx, 20.0, send_top + place_h() / 2.0, lane.label(), type_size::SM, Weight::Medium, if selected { t.accent_fg() } else { t.text_primary() });
                ctx.pop();
            }
            let m = self.mail.clone();
            area(ctx, Rect::new(8.0, fy, w - 16.0, place_h()), Color::TRANSPARENT, move || m.ask_settings());
            pergola::widgets::Glyph::new(phosphor::GEAR).size(14.0).color(t.text_secondary()).at(18.0, fy + place_h() / 2.0 - 7.0).emit(ctx);
            text(ctx, 38.0, fy + place_h() / 2.0, "Settings", type_size::SM, Weight::Regular, t.text_secondary());
            ctx.pop();
        }
    }

    /// The search box under the sidebar's heading: a press (or `/`) puts
    /// the caret in it; Mail takes the keys while it has it.
    fn search_box(&self, ctx: &mut Ctx, ui: &Ui, w: f32, y: f32) {
        let t = ctx.theme;
        let r = Rect::new(12.0, y + em(4.0), w - 24.0, search_h() - em(8.0));
        let typing = ui.search.as_ref().is_some_and(|s| s.typing);
        let m = self.mail.clone();
        let id = ctx.push(Node::Rect { rect: r, fill: if typing { t.focus_ring() } else { t.border_strong() }, radius: 5.0 });
        ctx.on_click(id, move || m.start_search());
        ctx.add(Node::Rect { rect: Rect::new(r.x() + 1.0, r.y() + 1.0, r.w() - 2.0, r.h() - 2.0), fill: t.bg_canvas(), radius: 4.0 });
        let cy = r.y() + r.h() / 2.0;
        let q = ui.search.as_ref().map_or("", |s| s.query.as_str());
        let tx = r.x() + em(10.0);
        let max = r.w() - em(20.0);
        if q.is_empty() {
            text(ctx, tx, cy, "Search", type_size::SM, Weight::Regular, t.text_secondary());
            if !typing {
                // Its key, and the palette's for everything else (§15.5).
                let hint = if self.mail.engine.prefs().single_keys { "/   Ctrl-K" } else { "Ctrl-K" };
                let kw = width(hint, type_size::XS, Weight::Regular);
                text(ctx, r.x() + r.w() - em(10.0) - kw, cy, hint, type_size::XS, Weight::Regular, t.text_secondary());
            }
        } else {
            // The end of a long query stays in view, with the caret.
            let shown = if width(q, type_size::SM, Weight::Regular) > max {
                let chars: Vec<char> = q.chars().collect();
                let mut k = 0;
                while k < chars.len() && width(&chars[k..].iter().collect::<String>(), type_size::SM, Weight::Regular) > max - em(10.0) {
                    k += 1;
                }
                format!("…{}", chars[k..].iter().collect::<String>())
            } else {
                q.to_string()
            };
            text(ctx, tx, cy, &shown, type_size::SM, Weight::Regular, t.text_primary());
        }
        if typing {
            let s = ui.search.as_ref().map(|s| (s.query.as_str(), s.caret)).unwrap_or(("", 0));
            let before = s.0.get(..s.1).unwrap_or(s.0);
            let cx = (tx + width(before, type_size::SM, Weight::Regular)).min(r.x() + r.w() - em(8.0));
            let lh = em(type_size::SM) * 1.3;
            ctx.add(Node::Rect { rect: Rect::new(cx, cy - lh / 2.0, 1.5, lh), fill: t.accent_fg(), radius: 0.0 });
        }
        ctx.pop();
    }

    /// The quick-filter chips under the list's header, wrapped to the
    /// list's width: their height.
    fn chips(&self, ctx: &mut Ctx, ui: &Ui, x0: f32, y_top: f32, w: f32) -> f32 {
        let t = ctx.theme;
        let (ch, gap) = (em(24.0), em(6.0));
        let (mut x, mut y) = (x0 + 12.0, y_top + em(4.0));
        let bits = self.mail.chips_on(ui);
        for (bit, label) in mail_engine::quick::CHIPS {
            let ic_w = 14.0 + space::XXS;
            let lw = width(label, type_size::XS, Weight::Medium) + ic_w + em(18.0);
            if x + lw > x0 + w - 12.0 && x > x0 + 12.0 {
                x = x0 + 12.0;
                y += ch + gap;
            }
            let on = bits & bit != 0;
            let r = Rect::new(x, y, lw, ch);
            ctx.add(Node::Rect { rect: Rect::new(r.x() - 1.0, r.y() - 1.0, r.w() + 2.0, r.h() + 2.0), fill: if on { t.accent_mark() } else { t.border_default() }, radius: ch / 2.0 + 1.0 });
            let m = self.mail.clone();
            let id = ctx.push(Node::Rect { rect: r, fill: if on { t.accent_bg() } else { t.bg_canvas() }, radius: ch / 2.0 });
            if !on && ctx.is_hovered(id) {
                if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                    *fill = t.state_hover();
                }
            }
            ctx.on_click(id, move || m.toggle_quick(bit));
            let fg = if on { t.accent_fg() } else { t.text_secondary() };
            pergola::widgets::Glyph::new(chip_icon(bit))
                .size(14.0)
                .color(fg)
                .at(x + em(8.0), y + ch / 2.0 - 7.0)
                .emit(ctx);
            text(ctx, x + em(8.0) + ic_w, y + ch / 2.0, label, type_size::XS, Weight::Medium, fg);
            ctx.pop();
            x += lw + gap;
        }
        // A search's results: its chips only (Save search keeps them).
        if ui.search.is_some() {
            return y + ch + em(8.0) - y_top;
        }
        // Grouping (§11.7): a press moves to the next way.
        let label = ui.group.label();
        let label_w = width(label, type_size::XS, Weight::Medium);
        let ic_w = 14.0 + space::XXS;
        let caret_w = space::XXS + 14.0;
        let lw = em(6.0) + ic_w + label_w + caret_w + em(6.0);
        if x + lw > x0 + w - 12.0 && x > x0 + 12.0 {
            x = x0 + 12.0;
            y += ch + gap;
        }
        let m = self.mail.clone();
        let grp_fg = if ui.group == Group::None { t.text_secondary() } else { t.accent_fg() };
        area(ctx, Rect::new(x, y, lw, ch), Color::TRANSPARENT, move || m.next_group());
        pergola::widgets::Glyph::new(phosphor::FUNNEL_SIMPLE)
            .size(14.0)
            .color(grp_fg)
            .at(x + em(6.0), y + ch / 2.0 - 7.0)
            .emit(ctx);
        text(ctx, x + em(6.0) + ic_w, y + ch / 2.0, label, type_size::XS, Weight::Medium, grp_fg);
        pergola::widgets::Glyph::new(phosphor::CARET_DOWN)
            .size(14.0)
            .color(grp_fg)
            .at(x + em(6.0) + ic_w + label_w + space::XXS, y + ch / 2.0 - 7.0)
            .emit(ctx);
        ctx.pop();
        x += lw + gap;
        // Filters on: keep them as a smart folder in the sidebar.
        if ui.quick != 0 {
            let label = "Save as folder";
            let lw = width(label, type_size::XS, Weight::Medium) + em(16.0);
            if x + lw > x0 + w - 12.0 && x > x0 + 12.0 {
                x = x0 + 12.0;
                y += ch + gap;
            }
            let m = self.mail.clone();
            area(ctx, Rect::new(x, y, lw, ch), Color::TRANSPARENT, move || m.save_filters());
            text(ctx, x + em(8.0), y + ch / 2.0, label, type_size::XS, Weight::Medium, t.accent_fg());
            ctx.pop();
        }
        y + ch + em(8.0) - y_top
    }

    /// The list; `menu`: with ≡ for the places at the header's left
    /// (narrow windows).
    fn list(&self, ctx: &mut Ctx, ui: &Ui, x0: f32, w: f32, y0: f32, h: f32, menu: bool) {
        let t = ctx.theme;
        let y_end = y0 + h;
        rect(ctx, Rect::new(x0 + w - 1.0, y0, 1.0, h), t.border_default());
        let hcy = y0 + head_h() / 2.0;
        let lead = if menu {
            let m = self.mail.clone();
            let gs = pergola::theme::icon::MD;
            area(ctx, Rect::new(x0 + 8.0, hcy - em(14.0), em(28.0), em(28.0)), Color::TRANSPARENT, move || m.toggle_side());
            pergola::widgets::Glyph::new(phosphor::LIST)
                .size(gs)
                .color(t.text_primary())
                .at(x0 + 8.0 + (em(28.0) - em(gs)) / 2.0, hcy - em(gs) * 0.75)
                .emit(ctx);
            ctx.pop();
            em(32.0)
        } else {
            0.0
        };
        let title = match &ui.search {
            // The Files view counts them: "12 files, 24 MB" (of the newest
            // RESULTS_MAX messages, said with a "+").
            Some(Search { view: Some(Lane::Files), hits, .. }) if !hits.is_empty() => {
                let (n, z) = ui.files_total;
                let more = if hits.len() >= mail_engine::search::RESULTS_MAX { "+" } else { "" };
                format!("{n}{more} file{}, {}", if n == 1 { "" } else { "s" }, mail_engine::files::size_words(z))
            }
            Some(Search { view: Some(v), .. }) => v.label().to_string(),
            Some(s) => match s.saved.and_then(|id| ui.saved.iter().find(|p| p.id == id)) {
                Some(p) => p.name.clone(),
                None if s.query.trim().is_empty() => "Search".into(),
                None => format!("{} found", if s.hits.len() >= mail_engine::search::RESULTS_MAX { format!("{}+", s.hits.len()) } else { s.hits.len().to_string() }),
            },
            None => ui.places.iter().find(|p| Some(p.folder) == ui.folder).map(|p| p.label.clone()).unwrap_or_default(),
        };
        let mut sw_x = x0 + w - 16.0;
        // A search: Save it as a place, or Remove the saved one; Close (Esc).
        if let Some(s) = &ui.search {
            let mut buttons: Vec<(&str, Box<dyn Fn()>)> = Vec::new();
            let m = self.mail.clone();
            buttons.push(("Close", Box::new(move || m.end_search())));
            match s.saved {
                Some(id) => {
                    let m = self.mail.clone();
                    buttons.push(("Remove", Box::new(move || m.forget_search(id))));
                }
                None if !s.query.trim().is_empty() && s.view.is_none() => {
                    let m = self.mail.clone();
                    buttons.push(("Save", Box::new(move || m.save_search())));
                }
                None => {}
            }
            // Mail outside what is kept here (§11.2).
            if s.view.is_none() && !s.typing && !s.query.trim().is_empty() {
                let m = self.mail.clone();
                match s.server {
                    None => buttons.push(("Search server", Box::new(move || m.search_server()))),
                    Some(true) => buttons.push(("Searching server…", Box::new(|| {}))),
                    Some(false) => {}
                }
            }
            for (label, on) in buttons {
                let lw = width(label, type_size::XS, Weight::Medium) + em(16.0);
                sw_x -= lw;
                area(ctx, Rect::new(sw_x, hcy - em(12.0), lw, em(24.0)), Color::TRANSPARENT, on);
                text(ctx, sw_x + em(8.0), hcy, label, type_size::XS, Weight::Medium, t.text_secondary());
                ctx.pop();
                sw_x -= em(2.0);
            }
        }
        text(ctx, x0 + 16.0 + lead, hcy, &fit(&title, type_size::LG, Weight::Semibold, sw_x - x0 - 24.0 - lead), type_size::LG, Weight::Semibold, t.text_primary());
        // Quick filters (§11.7): chips under the header, combinable.
        let searching = ui.search.as_ref().is_some_and(|s| s.view.is_none() && !s.query.trim().is_empty());
        let chips = if (ui.folder.is_some() && ui.search.is_none()) || searching { self.chips(ctx, ui, x0, y0 + head_h(), w) } else { 0.0 };
        self.mail.chips_h.set(chips);
        let top = y0 + head_h() + chips;
        let list_h = (y_end - top).max(0.0);
        if let Some(e) = &ui.error {
            text(ctx, x0 + 16.0, top + em(20.0), &fit(e, type_size::SM, Weight::Regular, w - 32.0), type_size::SM, Weight::Regular, t.danger_fg());
            return;
        }
        if ui.search.as_ref().is_some_and(|s| s.view == Some(Lane::SendStatus)) && !ui.send_rows.is_empty() {
            self.send_status(ctx, ui, Rect::new(x0, top, w - 1.0, list_h));
            return;
        }
        if ui.count == 0 {
            match &ui.search {
                Some(Search { view: Some(v), .. }) => {
                    let empty = match v {
                        Lane::Later => "Nothing set aside",
                        Lane::Dropped => "Nothing dropped",
                        Lane::People => "No mail from people",
                        Lane::Updates => "No updates",
                        Lane::Newsletters => "No newsletters",
                        Lane::NewSenders => "No one new is waiting",
                        Lane::ScreenedOut => "Nothing screened out",
                        Lane::Files => "No files in your mail",
                        Lane::SendStatus => "No JMAP send activity",
                    };
                    text(ctx, x0 + 16.0, top + em(20.0), empty, type_size::SM, Weight::Regular, t.text_secondary());
                }
                Some(s) if s.query.trim().is_empty() => {
                    let tips = ["Words anywhere, or from: to: subject:", "has:attachment  is:unread  is:flagged  in:archive", "before:2026-01-31  after:  larger:5M  smaller:"];
                    for (k, tip) in tips.iter().enumerate() {
                        text(ctx, x0 + 16.0, top + em(20.0) + k as f32 * em(22.0), &fit(tip, type_size::SM, Weight::Regular, w - 32.0), type_size::SM, Weight::Regular, t.text_secondary());
                    }
                }
                Some(_) => {
                    text(ctx, x0 + 16.0, top + em(20.0), "Nothing found", type_size::SM, Weight::Regular, t.text_secondary());
                }
                None if ui.folder.is_some() => {
                    let empty = if ui.quick != 0 { "Nothing matches these filters" } else { "Nothing here" };
                    text(ctx, x0 + 16.0, top + em(20.0), empty, type_size::SM, Weight::Regular, t.text_secondary());
                }
                None => {}
            }
            return;
        }
        if let Some(search) = ui.search.as_ref().filter(|s| s.hits.iter().any(|hit| !hit.files.is_empty())) {
            self.file_grid(ctx, search, ui.cursor, Rect::new(x0, top, w - 1.0, list_h));
            return;
        }
        let m = self.mail.clone();
        let cursor = ui.cursor;
        let now = (self.mail.now)();
        VirtualList::new(self.mail.list.clone(), Rect::new(x0, top, w - 1.0, list_h), ui.count, row_h(), move |i, ctx| {
            let t = ctx.theme;
            row(ctx, w - 1.0, row_h());
            // A section header (§11.7): its name, its unread count, and a
            // press folds it.
            if let Some(hd) = m.header(i) {
                let mm = m.clone();
                let label = hd.label.clone();
                area(ctx, Rect::new(6.0, 1.0, w - 13.0, row_h() - 2.0), if cursor == Some(i) { t.selection_bg() } else { Color::TRANSPARENT }, move || mm.fold(&label));
                let cy = row_h() - em(18.0);
                let mark = if hd.folded { phosphor::CARET_RIGHT } else { phosphor::CARET_DOWN };
                pergola::widgets::Glyph::new(mark).size(14.0).color(t.text_secondary()).at(16.0, cy - 7.0).emit(ctx);
                text(ctx, 16.0 + em(18.0), cy, &fit(&hd.label, type_size::SM, Weight::Semibold, w - 120.0), type_size::SM, Weight::Semibold, t.text_primary());
                let n = if hd.unread > 0 { format!("{} unread", hd.unread) } else { hd.rows.to_string() };
                let nw = width(&n, type_size::XS, Weight::Regular);
                text(ctx, w - 17.0 - nw, cy, &n, type_size::XS, Weight::Regular, t.text_secondary());
                ctx.add(Node::Rect { rect: Rect::new(12.0, row_h() - 1.0, w - 25.0, 1.0), fill: t.border_default(), radius: 0.0 });
                ctx.pop();
                ctx.pop();
                return;
            }
            let Some(r) = m.row(i) else {
                ctx.pop();
                return;
            };
            let sel = cursor == Some(i);
            let mm = m.clone();
            area(ctx, Rect::new(6.0, 1.0, w - 13.0, row_h() - 2.0), if sel { t.selection_bg() } else { Color::TRANSPARENT }, move || mm.open(i));
            if sel {
                ctx.add(Node::Rect { rect: Rect::new(6.0, 1.0, 3.0, row_h() - 2.0), fill: t.accent_mark(), radius: 1.5 });
            }
            let wt = if r.unread { Weight::Semibold } else { Weight::Regular };
            let date = crate::date_text(r.date, now);
            let dw = width(&date, type_size::SM, Weight::Regular);
            let count = if r.count > 1 { format!(" {}", r.count) } else { String::new() };
            let cw = width(&count, type_size::XS, Weight::Regular);
            let inner = w - 1.0 - 36.0;
            let line = em(20.0);
            let top = (row_h() - 3.0 * line) / 2.0;
            let people = fit(&r.people, type_size::SM, wt, inner - dw - cw - 12.0);
            let pw = width(&people, type_size::SM, wt);
            text(ctx, 20.0, top + line * 0.5, &people, type_size::SM, wt, t.text_primary());
            if !count.is_empty() {
                text(ctx, 20.0 + pw, top + line * 0.5, &count, type_size::XS, Weight::Regular, t.text_secondary());
            }
            text(ctx, w - 17.0 - dw, top + line * 0.5, &date, type_size::SM, Weight::Regular, t.text_primary());
            let subject = if r.subject.trim().is_empty() { "(no subject)" } else { &r.subject };
            text(ctx, 20.0, top + line * 1.5, &fit(subject, type_size::SM, wt, inner), type_size::SM, wt, t.text_primary());
            text(ctx, 20.0, top + line * 2.5, &fit(&r.preview, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, t.text_primary());
            ctx.pop();
            ctx.pop();
        })
        .key(100)
        .backdrop(t.bg_canvas())
        .emit(ctx);
    }

    fn send_status(&self, ctx: &mut Ctx, ui: &Ui, bounds: Rect) {
        use mail_engine::send::JmapSendStatus;

        let rows = ui.send_rows.clone();
        let height = em(76.0);
        let w = bounds.w();
        VirtualList::new(self.mail.list.clone(), bounds, rows.len(), height, move |i, ctx| {
            let t = ctx.theme;
            let item = &rows[i];
            let subject = if item.subject.trim().is_empty() { "(No subject)" } else { &item.subject };
            let label = match item.status {
                JmapSendStatus::Held => "Awaiting confirmation",
                JmapSendStatus::Canceled => "Canceled by server",
                JmapSendStatus::Accepted => "Accepted for sending",
            };
            row(ctx, w, height);
            text(ctx, 16.0, em(19.0), &fit(subject, type_size::SM, Weight::Semibold, w - 32.0), type_size::SM, Weight::Semibold, t.text_primary());
            text(ctx, 16.0, em(38.0), label, type_size::SM, Weight::Medium, t.text_primary());
            if item.status == JmapSendStatus::Held {
                let note = "This message may already have been sent.";
                text(ctx, 16.0, em(57.0), &fit(note, type_size::XS, Weight::Regular, w - 32.0), type_size::XS, Weight::Regular, t.text_secondary());
            }
            rect(ctx, Rect::new(12.0, height - 1.0, w - 24.0, 1.0), t.border_default());
            ctx.pop();
        }).key(104).backdrop(ctx.theme.bg_canvas()).emit(ctx);
    }

    /// One tile per attachment. Opening a tile selects its source message,
    /// where the attachment strip applies the existing Open and Quick look rules.
    fn file_grid(&self, ctx: &mut Ctx, search: &Search, cursor: Option<usize>, bounds: Rect) {
        let tiles: Vec<_> = search.hits.iter().enumerate().flat_map(|(i, hit)| {
            hit.files.iter().cloned().map(move |file| (i, file))
        }).collect();
        let cols = file_columns(bounds.w() + 1.0);
        let gap = em(6.0);
        let tile_w = (bounds.w() - gap) / cols as f32;
        let mail = self.mail.clone();
        let cache = mail.thumbnails.get_cloned();
        let scroll = mail.list.get();
        let shown = f64::from(bounds.h()) / scroll.zoom.settled.max(0.01);
        let height = f64::from(file_tile_h());
        let first = (scroll.physics.y / height).floor().max(0.0) as usize;
        let end = ((scroll.physics.y + shown) / height).ceil().max(first as f64) as usize;
        mail.visible_pictures.borrow_mut().extend(tiles.iter().skip(first.saturating_mul(cols))
            .take((end - first).saturating_mul(cols))
            .filter(|(_, file)| file.size <= limen::doc_viewer::THUMBNAIL_INPUT_MAX as u64)
            .filter_map(|(_, file)| file.picture.clone())
            .take(THUMBNAIL_CACHE_MAX));
        let background = ctx.theme.bg_canvas();
        VirtualList::new(mail.list.clone(), bounds, tiles.len().div_ceil(cols), file_tile_h(), move |r, ctx| {
            let t = ctx.theme;
            row(ctx, bounds.w(), file_tile_h());
            for (col, (i, file)) in tiles.iter().skip(r * cols).take(cols).enumerate() {
                let i = *i;
                let x = gap + col as f32 * tile_w;
                let mail = mail.clone();
                let fill = if cursor == Some(i) { t.selection_bg() } else { t.bg_elevated() };
                let radius = pergola::theme::radius::MD;
                let edge = pergola::theme::stroke::DEFAULT;
                let card = Rect::new(x, gap, tile_w - gap, file_tile_h() - gap);
                ctx.add(Node::Rect { rect: card, fill: t.border_default(), radius });
                let face = Rect::new(card.x() + edge, card.y() + edge, card.w() - 2.0 * edge, card.h() - 2.0 * edge);
                let id = ctx.push(Node::Rect { rect: face, fill, radius: radius - edge });
                if let Some(overlay) = ctx.is_pressed(id).then(|| t.state_pressed())
                    .or_else(|| ctx.is_hovered(id).then(|| t.state_hover()))
                {
                    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                        *fill = overlay.over(*fill);
                    }
                }
                ctx.on_click(id, move || mail.open(i));
                let image = file.picture.as_ref().and_then(|part| {
                    cache.iter().find(|(key, _)| key == part).and_then(|(_, image)| image.as_ref())
                });
                if let Some(image) = image {
                    let pixels = image.data();
                    let scale = ((tile_w - gap - em(20.0)) / pixels.width as f32)
                        .min(em(44.0) / pixels.height as f32);
                    let (w, h) = (pixels.width as f32 * scale, pixels.height as f32 * scale);
                    let left = x + (tile_w - gap - w) / 2.0;
                    ctx.add(Node::Image { rect: Rect::new(left, em(32.0) - h / 2.0, w, h), image: image.clone() });
                } else {
                    pergola::widgets::Glyph::new(phosphor::FILE)
                        .size(30.0).color(t.text_primary()).at(x + em(10.0), em(21.0)).emit(ctx);
                }
                let label = fit(&file.name, type_size::SM, Weight::Semibold, tile_w - gap - em(20.0));
                text(ctx, x + em(10.0), em(64.0), &label, type_size::SM, Weight::Semibold, t.text_primary());
                let size = mail_engine::files::size_words(file.size);
                text(ctx, x + em(10.0), em(86.0), &size, type_size::SM, Weight::Regular, t.text_primary());
                ctx.pop();
            }
            ctx.pop();
        })
        .key(100)
        .backdrop(background)
        .emit(ctx);
    }

    /// The reader; `back`: alone in the window, with Back (narrow).
    fn reader(&self, ctx: &mut Ctx, ui: &Ui, x0: f32, w: f32, y0: f32, h: f32, back: bool) {
        let t = ctx.theme;
        let y_end = y0 + h;
        // The link bar takes the reader's foot (§7.6, §15.2).
        let y_end = match &ui.link {
            Some(l) => {
                let bh = link_bar_h(l);
                self.link_bar(ctx, l, x0, y_end - bh, w, bh);
                y_end - bh
            }
            None => y_end,
        };
        let Some(s) = &ui.reading else {
            if ui.count > 0 {
                let msg = "Choose a message to read";
                text(ctx, x0 + (w - width(msg, type_size::SM, Weight::Regular)) / 2.0, y0 + (y_end - y0) / 2.0, msg, type_size::SM, Weight::Regular, t.text_secondary());
            }
            return;
        };
        let pad = if back { 32.0f32.min(w * 0.05).max(12.0) } else { 32.0 };
        let col = w.min(read_max() + 2.0 * pad);
        let x = x0 + (w - col) / 2.0 + pad;
        let tw = col - 2.0 * pad;
        let mut lead = 0.0;
        if back {
            let bw = width("‹ Back", type_size::XS, Weight::Medium) + em(18.0);
            let mm = self.mail.clone();
            area(ctx, Rect::new(x0 + 8.0, y0 + em(34.0) - em(12.0), bw, em(24.0)), t.bg_window(), move || {
                mm.back();
            });
            text(ctx, x0 + 8.0 + em(9.0), y0 + em(34.0), "‹ Back", type_size::XS, Weight::Medium, t.text_primary());
            ctx.pop();
            lead = (x0 + 8.0 + bw + em(8.0) - x).max(0.0);
        }
        // The heading: the subject in full, who is in it (actions live in HeaderBar's QuickAccessBar).
        let sw = (tw - lead).max(0.0);
        text(ctx, x + lead, y0 + em(34.0), &fit(&s.subject, type_size::XL, Weight::Semibold, sw), type_size::XL, Weight::Semibold, t.text_primary());
        if !s.people.is_empty() {
            text(ctx, x, y0 + em(62.0), &fit(&s.people, type_size::SM, Weight::Regular, tw), type_size::SM, Weight::Regular, t.text_secondary());
        }
        let read_top = y0 + read_head_h();
        rect(ctx, Rect::new(x, read_top - 1.0, tw, 1.0), t.border_default());
        let key = (s.version, tw.to_bits());
        let items = {
            let mut c = self.laid.borrow_mut();
            match &*c {
                Some((v, wb, l)) if (*v, *wb) == key => l.clone(),
                _ => {
                    let l = Rc::new(lay_out(s, tw));
                    *c = Some((key.0, key.1, l.clone()));
                    l
                }
            }
        };
        let shown = Rc::new(s.clone());
        let (m, lh, xi) = (self.mail.clone(), line_h(), x - x0);
        // With an HTML body framed, the lines above it take at most what
        // they need, up to two fifths of the reader, and the frame the rest.
        let area_h = (y_end - read_top).max(0.0);
        let look = ui.look.as_ref().filter(|_| self.mail.look_shown(ui));
        let list_h = match (s.framed, look) {
            (Some(_), _) | (_, Some(_)) => (items.len() as f32 * lh).min((area_h * 0.4).max(3.0 * lh)).min(area_h),
            _ => area_h,
        };
        if let Some(l) = look {
            self.look_pane(ctx, l, x0, read_top + list_h, w, y_end);
        } else if s.framed.is_some() {
            let fy = read_top + list_h;
            rect(ctx, Rect::new(x0 + 16.0, fy, w - 32.0, 1.0), t.border_default());
            // The slot the doc-viewer is bound into (an opaque rect until it is).
            let id = ctx.add(Node::Rect { rect: Rect::new(x0 + 1.0, fy + 1.0, w - 1.0, (y_end - fy - 1.0).max(0.0)), fill: t.bg_canvas(), radius: 0.0 });
            ctx.slot(id, FRAME_SLOT);
        }
        VirtualList::new(self.mail.reader.clone(), Rect::new(x0, read_top, w, list_h), items.len(), lh, move |i, ctx| {
            row(ctx, w, lh);
            draw_item(ctx, &items[i], &shown, &m, xi, tw, lh);
            ctx.pop();
        })
        .key(200)
        .backdrop(t.bg_canvas())
        .emit(ctx);
        if let Some(k) = ui.later_sheet {
            self.later_sheet(ctx, k, x0 + w - 16.0, read_top + 8.0);
        }
        if let Some(o) = &ui.open_with {
            self.open_with_sheet(ctx, o, x0 + w - 16.0, read_top + 8.0);
        }
    }

    /// Open with… (§8.2): the apps that open the attachment, the default
    /// marked; a press on one opens it there.
    fn open_with_sheet(&self, ctx: &mut Ctx, o: &OpenWith, right: f32, y0: f32) {
        let t = ctx.theme;
        let row_h = em(30.0);
        let sw = em(300.0);
        let rows = match &o.apps {
            Some(Ok(a)) => a.len().max(1),
            _ => 1,
        };
        let sh = em(44.0) + rows as f32 * row_h + row_h + em(8.0);
        let (sx, sy) = (right - sw, y0);
        ctx.push(Node::Rect { rect: Rect::new(sx - 1.0, sy - 1.0, sw + 2.0, sh + 2.0), fill: t.border_strong(), radius: 9.0 });
        ctx.add(Node::Rect { rect: Rect::new(sx, sy, sw, sh), fill: t.bg_window(), radius: 8.0 });
        let title = fit(&format!("Open {} with", o.name), type_size::SM, Weight::Semibold, sw - em(24.0));
        text(ctx, sx + em(12.0), sy + em(22.0), &title, type_size::SM, Weight::Semibold, t.text_primary());
        let mut y = sy + em(40.0);
        match &o.apps {
            None => {
                text(ctx, sx + em(12.0), y + row_h / 2.0, "Finding apps…", type_size::SM, Weight::Regular, t.text_secondary());
            }
            Some(Err(why)) => {
                text(ctx, sx + em(12.0), y + row_h / 2.0, &fit(why, type_size::SM, Weight::Regular, sw - em(24.0)), type_size::SM, Weight::Regular, t.warning_fg());
            }
            Some(Ok(apps)) if apps.is_empty() => {
                text(ctx, sx + em(12.0), y + row_h / 2.0, "No app opens this kind of file.", type_size::SM, Weight::Regular, t.text_secondary());
            }
            Some(Ok(apps)) => {
                for (id, name, default) in apps {
                    let (m, id) = (self.mail.clone(), id.clone());
                    area(ctx, Rect::new(sx + em(6.0), y, sw - em(12.0), row_h), Color::TRANSPARENT, move || m.open_with(&id, pergola::clipboard::current_activation()));
                    text(ctx, sx + em(12.0), y + row_h / 2.0, &fit(name, type_size::SM, Weight::Regular, sw - em(100.0)), type_size::SM, Weight::Regular, t.text_primary());
                    if *default {
                        let d = "default";
                        text(ctx, sx + sw - em(12.0) - width(d, type_size::XS, Weight::Regular), y + row_h / 2.0, d, type_size::XS, Weight::Regular, t.text_tertiary());
                    }
                    ctx.pop();
                    y += row_h;
                }
                y -= row_h;
            }
        }
        y += row_h + em(4.0);
        let m = self.mail.clone();
        let cw = width("Cancel", type_size::XS, Weight::Medium) + em(16.0);
        area(ctx, Rect::new(sx + sw - em(12.0) - cw, y, cw, em(24.0)), Color::TRANSPARENT, move || {
            m.close_open_with();
        });
        text(ctx, sx + sw - em(12.0) - cw + em(8.0), y + em(12.0), "Cancel", type_size::XS, Weight::Medium, t.accent_fg());
        ctx.pop();
        ctx.pop();
    }

    /// The Later sheet (§11.4): what for, then when (each with its key).
    fn later_sheet(&self, ctx: &mut Ctx, k: u8, right: f32, y0: f32) {
        use mail_engine::later::{kind_label, When};
        use mail_store::later::kind;
        let t = ctx.theme;
        let row_h = em(30.0);
        let sw = em(300.0);
        let note_h = em(30.0);
        let sh = em(16.0) + em(28.0) + em(8.0) + note_h + 5.0 * row_h + em(12.0);
        let (sx, sy) = (right - sw, y0);
        ctx.push(Node::Rect { rect: Rect::new(sx - 1.0, sy - 1.0, sw + 2.0, sh + 2.0), fill: t.border_strong(), radius: 9.0 });
        ctx.add(Node::Rect { rect: Rect::new(sx, sy, sw, sh), fill: t.bg_window(), radius: 8.0 });
        let mut bx = sx + em(12.0);
        let cy = sy + em(16.0) + em(14.0);
        for kk in [kind::REPLY, kind::READ, kind::DO, kind::WAITING] {
            let l = kind_label(kk);
            let lw = width(l, type_size::XS, Weight::Medium) + em(16.0);
            let m = self.mail.clone();
            area(ctx, Rect::new(bx, cy - em(12.0), lw, em(24.0)), if kk == k { t.selection_bg() } else { Color::TRANSPARENT }, move || m.later_kind(kk));
            text(ctx, bx + em(8.0), cy, l, type_size::XS, Weight::Medium, if kk == k { t.text_primary() } else { t.text_secondary() });
            ctx.pop();
            bx += lw + em(4.0);
        }
        // The note (`n`): one line, shown when it comes back.
        let ui = self.mail.ui.get_cloned();
        let ny = sy + em(16.0) + em(28.0) + em(8.0);
        let m = self.mail.clone();
        let fill = if ui.later_noting { t.bg_canvas() } else { Color::TRANSPARENT };
        area(ctx, Rect::new(sx + em(6.0), ny, sw - em(12.0), note_h), fill, move || m.later_noting(true));
        let shown = if ui.later_note.is_empty() && !ui.later_noting { "Add a note".to_string() } else if ui.later_noting { format!("{}|", ui.later_note) } else { ui.later_note.clone() };
        let shown = fit(&shown, type_size::SM, Weight::Regular, sw - em(56.0));
        let c = if ui.later_note.is_empty() && !ui.later_noting { t.text_tertiary() } else { t.text_primary() };
        text(ctx, sx + em(14.0), ny + note_h / 2.0, &shown, type_size::SM, Weight::Regular, c);
        if !ui.later_noting {
            text(ctx, sx + sw - em(14.0) - width("n", type_size::XS, Weight::Regular), ny + note_h / 2.0, "n", type_size::XS, Weight::Regular, t.text_tertiary());
        }
        ctx.pop();
        let now = (self.mail.now)();
        let mut y = ny + note_h;
        for (i, w) in When::ALL.iter().enumerate() {
            let m = self.mail.clone();
            let w = *w;
            area(ctx, Rect::new(sx + em(6.0), y, sw - em(12.0), row_h), Color::TRANSPARENT, move || m.later(w));
            text(ctx, sx + em(14.0), y + row_h / 2.0, w.label(), type_size::SM, Weight::Regular, t.text_primary());
            let when = crate::date_text(w.at(now), now);
            let key = (i + 1).to_string();
            let kw = width(&key, type_size::XS, Weight::Regular);
            let ww = width(&when, type_size::XS, Weight::Regular);
            text(ctx, sx + sw - em(14.0) - kw - em(12.0) - ww, y + row_h / 2.0, &when, type_size::XS, Weight::Regular, t.text_secondary());
            text(ctx, sx + sw - em(14.0) - kw, y + row_h / 2.0, &key, type_size::XS, Weight::Regular, t.text_tertiary());
            ctx.pop();
            y += row_h;
        }
        ctx.pop();
    }
}

impl MailView {
    /// Quick look (§8.1): the attachment's name and Close over its text,
    /// its viewer's slot, or why it can't be shown.
    fn look_pane(&self, ctx: &mut Ctx, l: &LookPane, x0: f32, y0: f32, w: f32, h: f32) {
        let t = ctx.theme;
        rect(ctx, Rect::new(x0 + 1.0, y0, w - 1.0, 1.0), t.border_default());
        let bar = em(36.0);
        rect(ctx, Rect::new(x0 + 1.0, y0 + 1.0, w - 1.0, bar), t.bg_window());
        let cy = y0 + 1.0 + bar / 2.0;
        let close = "Close";
        let cw = width(close, type_size::XS, Weight::Medium) + em(16.0);
        let m = self.mail.clone();
        area(ctx, Rect::new(x0 + w - 12.0 - cw, cy - em(11.0), cw, em(22.0)), t.bg_canvas(), move || m.close_look());
        text(ctx, x0 + w - 12.0 - cw + em(8.0), cy, close, type_size::XS, Weight::Medium, t.text_primary());
        ctx.pop();
        let name = fit(&l.file.name, type_size::SM, Weight::Semibold, (w - cw - em(48.0)) * 0.6);
        let nw = width(&name, type_size::SM, Weight::Semibold);
        text(ctx, x0 + 16.0, cy, &name, type_size::SM, Weight::Semibold, t.text_primary());
        text(ctx, x0 + 16.0 + nw + em(8.0), cy, &fit(&l.file.words, type_size::XS, Weight::Regular, w - nw - cw - em(48.0)), type_size::XS, Weight::Regular, t.text_secondary());
        let top = y0 + 1.0 + bar;
        let body = Rect::new(x0 + 1.0, top, w - 1.0, (h - top).max(0.0));
        match &l.body {
            LookBody::Viewer => {
                let id = ctx.add(Node::Rect { rect: body, fill: t.bg_canvas(), radius: 0.0 });
                ctx.slot(id, LOOK_SLOT);
            }
            LookBody::No(why) => {
                text(ctx, x0 + 16.0, top + em(24.0), &fit(why, type_size::SM, Weight::Regular, w - 32.0), type_size::SM, Weight::Regular, t.text_secondary());
            }
            LookBody::Text { text: s, cut } => {
                let lh = line_h();
                let mut lines: Vec<String> = s.lines().map(|l| l.replace('\t', "    ")).collect();
                if *cut {
                    lines.push("…".into());
                }
                let lines = Rc::new(lines);
                VirtualList::new(self.mail.look_scroll.clone(), body, lines.len(), lh, move |i, ctx| {
                    let t = ctx.theme;
                    let st = TextStyle { family: font::MONO.into(), size: type_size::SM, weight: Weight::Regular, color: t.text_primary() };
                    let hh = em(type_size::SM) * 1.5;
                    ctx.add(Node::Text { rect: Rect::new(16.0, lh / 2.0 - hh / 2.0, 0.0, hh), content: lines[i].clone(), style: st });
                })
                .key(201)
                .backdrop(t.bg_canvas())
                .emit(ctx);
            }
        }
    }
}

fn link_bar_h(l: &LinkBar) -> f32 {
    let second = l.note.is_some() || l.bar.as_ref().map_or(true, |b| b.says.is_some() || b.via.is_some());
    if second { em(60.0) } else { em(40.0) }
}

impl MailView {
    fn link_bar(&self, ctx: &mut Ctx, l: &LinkBar, x0: f32, y0: f32, w: f32, h: f32) {
        let t = ctx.theme;
        rect(ctx, Rect::new(x0 + 1.0, y0, w - 1.0, h), t.bg_window());
        rect(ctx, Rect::new(x0 + 1.0, y0, w - 1.0, 1.0), t.border_default());
        let x = x0 + 16.0;
        let cy = y0 + em(20.0);
        // The buttons at the right: Open, Copy, close.
        let mut bx = x0 + w - 12.0;
        let m = self.mail.clone();
        let cw = em(24.0);
        bx -= cw;
        let cr = Rect::new(bx, cy - em(12.0), cw, em(24.0));
        let cid = ctx.push(Node::Rect { rect: cr, fill: t.border_strong(), radius: radius::SM });
        let cfill = if ctx.is_pressed(cid) {
            t.state_pressed().over(t.bg_elevated())
        } else if ctx.is_hovered(cid) {
            t.state_hover().over(t.bg_elevated())
        } else {
            t.bg_elevated()
        };
        ctx.add(Node::Rect {
            rect: Rect::new(cr.x() + stroke::DEFAULT, cr.y() + stroke::DEFAULT, (cr.w() - 2.0 * stroke::DEFAULT).max(1.0), (cr.h() - 2.0 * stroke::DEFAULT).max(1.0)),
            fill: cfill,
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });
        ctx.on_click(cid, move || m.close_link());
        pergola::widgets::Glyph::new(phosphor::X)
            .size(14.0)
            .color(t.text_primary())
            .at(bx + (cw - 14.0) / 2.0, cy - 7.0)
            .emit(ctx);
        ctx.pop();
        bx -= em(6.0);
        let mut button = |ctx: &mut Ctx, label: &str, emphasized: bool, on: Box<dyn Fn()>| -> f32 {
            let lw = width(label, type_size::XS, Weight::Medium) + em(18.0);
            bx -= lw;
            let r = Rect::new(bx, cy - em(12.0), lw, em(24.0));
            let edge = if emphasized { t.accent_mark() } else { t.border_strong() };
            let id = ctx.push(Node::Rect { rect: r, fill: edge, radius: radius::SM });
            let base = if emphasized { t.accent_bg() } else { t.bg_elevated() };
            let fill = if ctx.is_pressed(id) {
                t.state_pressed().over(base)
            } else if ctx.is_hovered(id) {
                t.state_hover().over(base)
            } else {
                base
            };
            ctx.add(Node::Rect {
                rect: Rect::new(r.x() + stroke::DEFAULT, r.y() + stroke::DEFAULT, (r.w() - 2.0 * stroke::DEFAULT).max(1.0), (r.h() - 2.0 * stroke::DEFAULT).max(1.0)),
                fill,
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            });
            ctx.on_click(id, on);
            text(ctx, bx + em(9.0), cy, label, type_size::XS, Weight::Medium, if emphasized { t.accent_fg() } else { t.text_primary() });
            ctx.pop();
            bx -= em(6.0);
            bx
        };
        let ok = l.bar.is_ok();
        if ok {
            let m = self.mail.clone();
            button(ctx, "Copy", false, Box::new(move || m.copy_link()));
            let m = self.mail.clone();
            button(ctx, "Open", true, Box::new(move || m.open_link(pergola::clipboard::current_activation())));
        }
        let room = bx - x - em(8.0);
        match &l.bar {
            Ok(b) => {
                // "Opens https://dash.acme.example/q4": the domain bold, the rest light.
                let mut tx = x;
                for (s, wt, c) in [
                    ("Opens ".to_string(), Weight::Regular, t.text_secondary()),
                    (b.lead.clone(), Weight::Regular, t.text_secondary()),
                    (b.sub.clone(), Weight::Regular, t.text_secondary()),
                    (b.domain.clone(), Weight::Semibold, t.text_primary()),
                    (b.rest.clone(), Weight::Regular, t.text_tertiary()),
                ] {
                    if s.is_empty() || tx >= x + room {
                        continue;
                    }
                    let s = fit(&s, type_size::SM, wt, x + room - tx);
                    text(ctx, tx, cy, &s, type_size::SM, wt, c);
                    tx += width(&s, type_size::SM, wt);
                }
                let second = match (&l.note, &b.says, b.via) {
                    (Some(n), _, _) => Some((n.clone(), t.text_secondary())),
                    (None, Some(says), _) => Some((format!("The link's text says {says}, but it goes to {}", b.domain), t.warning_fg())),
                    (None, None, _) if b.scanned == Some(crate::links::OWN_SCANNER) => Some(("Opens through your company's link scanner".into(), t.text_secondary())),
                    (None, None, _) if b.scanned.is_some() => Some((format!("Opens through {}, your company's link scanning", b.scanned.unwrap_or_default()), t.text_secondary())),
                    (None, None, Some("Mimecast")) => Some(("Through Mimecast, which keeps the destination on its servers".into(), t.text_secondary())),
                    (None, None, Some(v)) => Some((format!("Unwrapped from {v}"), t.text_secondary())),
                    _ => None,
                };
                if let Some((s, c)) = second {
                    text(ctx, x, y0 + em(42.0), &fit(&s, type_size::XS, Weight::Regular, w - 32.0), type_size::XS, Weight::Regular, c);
                }
            }
            Err(why) => {
                text(ctx, x, cy, &fit("This link can't be opened from Mail", type_size::SM, Weight::Semibold, room), type_size::SM, Weight::Semibold, t.danger_fg());
                text(ctx, x, y0 + em(42.0), &fit(why, type_size::XS, Weight::Regular, w - 32.0), type_size::XS, Weight::Regular, t.text_secondary());
            }
        }
        let _ = h;
    }
}

fn draw_item(ctx: &mut Ctx, item: &Item, s: &Shown, mail: &Mail, x: f32, tw: f32, lh: f32) {
    let t = ctx.theme;
    let cy = lh / 2.0;
    match item {
        Item::Folded(k) => {
            let msg = &s.msgs[*k];
            let mm = mail.clone();
            let k = *k;
            area(ctx, Rect::new(x - 8.0, 1.0, tw + 16.0, lh - 2.0), Color::TRANSPARENT, move || mm.toggle(k));
            let dw = width(&msg.date, type_size::XS, Weight::Regular);
            let wt = if msg.new { Weight::Semibold } else { Weight::Regular };
            let name = fit(&msg.sender.name, type_size::SM, wt, em(160.0));
            let nw = width(&name, type_size::SM, wt);
            text(ctx, x, cy, &name, type_size::SM, wt, t.text_primary());
            text(ctx, x + nw + em(10.0), cy, &fit(&msg.preview, type_size::SM, Weight::Regular, tw - nw - dw - em(24.0)), type_size::SM, Weight::Regular, t.text_secondary());
            text(ctx, x + tw - dw, cy, &msg.date, type_size::XS, Weight::Regular, t.text_secondary());
            ctx.pop();
        }
        Item::From(k) => {
            let msg = &s.msgs[*k];
            let dw = width(&msg.date, type_size::XS, Weight::Regular);
            // A press on an open message's sender line folds it (not the last one).
            if *k + 1 < s.msgs.len() {
                let (mm, k) = (mail.clone(), *k);
                area(ctx, Rect::new(x - 8.0, 1.0, tw + 16.0, lh - 2.0), Color::TRANSPARENT, move || mm.toggle(k));
            }
            let name = fit(&msg.sender.name, type_size::SM, Weight::Semibold, tw * 0.6);
            let nw = width(&name, type_size::SM, Weight::Semibold);
            text(ctx, x, cy, &name, type_size::SM, Weight::Semibold, t.text_primary());
            let (mark, color) = match msg.sender.check {
                Check::Verified => (format!("{} ✓", msg.sender.detail), t.success_fg()),
                Check::NotVerified => (if msg.sender.detail.is_empty() { "not verified".to_string() } else { format!("{} · not verified", msg.sender.detail) }, t.warning_fg()),
                Check::NotYet => (msg.sender.detail.clone(), t.text_secondary()),
            };
            let mark = if mark.trim().is_empty() { String::new() } else { format!("· {mark}") };
            text(ctx, x + nw + em(6.0), cy, &fit(&mark, type_size::SM, Weight::Regular, tw - nw - dw - em(20.0)), type_size::SM, Weight::Regular, color);
            text(ctx, x + tw - dw, cy, &msg.date, type_size::XS, Weight::Regular, t.text_secondary());
            if *k + 1 < s.msgs.len() {
                ctx.pop();
            }
        }
        Item::To(k) => {
            text(ctx, x, cy, &fit(&format!("To {}", s.msgs[*k].to), type_size::XS, Weight::Regular, tw), type_size::XS, Weight::Regular, t.text_secondary());
        }
        Item::Who(k) => {
            let Some((l, warn)) = &s.msgs[*k].who else { return };
            text(ctx, x, cy, &fit(l, type_size::XS, if *warn { Weight::Semibold } else { Weight::Regular }, tw), type_size::XS, if *warn { Weight::Semibold } else { Weight::Regular }, if *warn { t.danger_fg() } else { t.text_secondary() });
        }
        Item::RepliesTo(k) => {
            let r = s.msgs[*k].sender.replies_to.clone().unwrap_or_default();
            text(ctx, x, cy, &fit(&format!("Replies go to {r}"), type_size::XS, Weight::Regular, tw), type_size::XS, Weight::Regular, t.warning_fg());
        }
        Item::Invitation(k) => {
            let m=mail.clone();
            let msg=s.msgs[*k].msg;
            area(ctx,Rect::new(x,cy-em(12.),em(205.),em(24.)),t.bg_window(),move || {
                if let Some(press)=pergola::clipboard::current_activation() { *m.invitation_ask.borrow_mut()=Some((msg,press)); }
            });
            text(ctx,x+em(8.),cy,"Review in Calendar…",type_size::SM,Weight::Semibold,t.text_primary());
            ctx.pop();
        }
        Item::Smime(k) | Item::Pgp(k) => {
            let line = match item { Item::Smime(_) => s.msgs[*k].smime.as_ref(), _ => s.msgs[*k].body.as_ref().and_then(|b| b.pgp.as_ref()) };
            let Some((l, tone)) = line else { return };
            let c = match tone {
                sender::Tone::Good => t.success_fg(),
                sender::Tone::Warn => t.warning_fg(),
                sender::Tone::Bad => t.danger_fg(),
                sender::Tone::Plain => t.text_secondary(),
            };
            text(ctx, x, cy, &fit(l, type_size::XS, Weight::Regular, tw), type_size::XS, Weight::Regular, c);
        }
        Item::Note(l) => {
            text(ctx, x, cy, l, type_size::SM, Weight::Regular, t.text_secondary());
        }
        Item::Files => {
            let names: Vec<&str> = s.msgs.iter().flat_map(|m| m.files.iter().map(String::as_str)).collect();
            let label = format!("{} in this conversation: {}", if names.len() == 1 { "1 file".to_string() } else { format!("{} files", names.len()) }, names.join(", "));
            let b = "Show them";
            let bw = width(b, type_size::XS, Weight::Medium) + em(18.0);
            let label = fit(&label, type_size::XS, Weight::Medium, (tw - bw - em(12.0)).max(em(60.0)));
            pergola::widgets::Glyph::new(phosphor::PAPERCLIP).size(type_size::SM).color(t.text_secondary()).at(x, cy - em(type_size::SM) * 0.75).emit(ctx);
            let lx = x + em(20.0);
            text(ctx, lx, cy, &label, type_size::XS, Weight::Medium, t.text_secondary());
            let bx = lx + width(&label, type_size::XS, Weight::Medium) + em(12.0);
            let m = mail.clone();
            area(ctx, Rect::new(bx, cy - em(11.0), bw, em(22.0)), t.bg_window(), move || m.show_files());
            text(ctx, bx + em(9.0), cy, b, type_size::XS, Weight::Medium, t.text_primary());
            ctx.pop();
        }
        Item::Later => {
            let now = (mail.now)();
            // Keys on the buttons only when single keys are on.
            let singles = mail.engine.prefs().single_keys;
            let key = |k: &'static str| if singles { k } else { "" };
            if let (None, Some((_, l, at))) = (&s.later, &s.dropped) {
                let mut label = format!("Dropped {} · was {}", crate::date_text(*at, now), mail_engine::later::kind_label(l.kind));
                if !l.note.is_empty() {
                    label += &format!(": {}", l.note);
                }
                let (b, k) = ("Restore", key("u"));
                let bw = width(b, type_size::XS, Weight::Medium) + width(k, type_size::XS, Weight::Regular) + em(26.0);
                let label = fit(&label, type_size::XS, Weight::Medium, (tw - bw - em(12.0)).max(em(60.0)));
                text(ctx, x, cy, &label, type_size::XS, Weight::Medium, t.text_secondary());
                let bx = x + width(&label, type_size::XS, Weight::Medium) + em(12.0);
                let m = mail.clone();
                area(ctx, Rect::new(bx, cy - em(11.0), bw, em(22.0)), t.bg_window(), move || { m.later_restore(); });
                text(ctx, bx + em(8.0), cy, b, type_size::XS, Weight::Medium, t.text_primary());
                text(ctx, bx + bw - em(8.0) - width(k, type_size::XS, Weight::Regular), cy, k, type_size::XS, Weight::Regular, t.text_tertiary());
                ctx.pop();
                return;
            }
            let Some((_, l)) = &s.later else { return };
            let kind = mail_engine::later::kind_label(l.kind);
            let set = crate::date_text(l.set_at, now);
            let mut label = if l.back {
                format!("Back · {kind} · set aside {set}")
            } else if l.due <= now {
                format!("{kind} · overdue since {}", crate::date_text(l.due, now))
            } else {
                format!("{kind} · comes back {}", crate::date_text(l.due, now))
            };
            if !l.note.is_empty() {
                label += &format!(": {}", l.note);
            }
            if l.pushed >= 3 {
                label += &format!(" · pushed back {} times", l.pushed);
            }
            // Pushed back three times: the review's question, here (§11.4).
            let buttons: Vec<(&str, &str, Box<dyn Fn()>)> = if l.pushed >= mail_engine::later::PUSHED_ASK && !l.back {
                vec![
                    ("Do it now", "", { let m = mail.clone(); Box::new(move || { m.later_now(); }) }),
                    ("Drop", key("x"), { let m = mail.clone(); Box::new(move || { m.later_drop(); }) }),
                    ("Someday", "", { let m = mail.clone(); Box::new(move || { m.later_someday(); }) }),
                ]
            } else {
                vec![
                    ("Done", key("d"), { let m = mail.clone(); Box::new(move || { m.later_done(); }) }),
                    ("Later", key("l"), { let m = mail.clone(); Box::new(move || m.ask_later()) }),
                    ("Drop", key("x"), { let m = mail.clone(); Box::new(move || { m.later_drop(); }) }),
                ]
            };
            let bw: f32 = buttons.iter().map(|(l, k, _)| width(l, type_size::XS, Weight::Medium) + width(k, type_size::XS, Weight::Regular) + em(32.0)).sum();
            let label = fit(&label, type_size::XS, Weight::Medium, (tw - bw - em(12.0)).max(em(60.0)));
            text(ctx, x, cy, &label, type_size::XS, Weight::Medium, if l.back || l.due <= now { t.accent_fg() } else { t.text_secondary() });
            let mut bx = x + width(&label, type_size::XS, Weight::Medium) + em(12.0);
            for (l, k, on) in buttons {
                let lw = width(l, type_size::XS, Weight::Medium) + width(k, type_size::XS, Weight::Regular) + em(26.0);
                area(ctx, Rect::new(bx, cy - em(11.0), lw, em(22.0)), t.bg_window(), on);
                text(ctx, bx + em(8.0), cy, l, type_size::XS, Weight::Medium, t.text_primary());
                text(ctx, bx + lw - em(8.0) - width(k, type_size::XS, Weight::Regular), cy, k, type_size::XS, Weight::Regular, t.text_tertiary());
                ctx.pop();
                bx += lw + em(6.0);
            }
        }
        Item::CameTo(k) => {
            let m = &s.msgs[*k];
            let Some(c) = &m.came_to else { return };
            let (label, color) = if c.off {
                (format!("Sent to {}, which you turned off", c.addr), t.text_secondary())
            } else if c.leaked {
                (format!("Sent to {}, made for {}, but from someone else: it may have been passed on", c.addr, c.made_for), t.warning_fg())
            } else {
                (format!("Sent to {}, the address you made for {}", c.addr, c.made_for), t.text_secondary())
            };
            let b = if c.off { "Turn it back on" } else { "Turn this address off" };
            let bw = width(b, type_size::XS, Weight::Medium) + em(16.0);
            let label = fit(&label, type_size::XS, Weight::Regular, (tw - bw - em(12.0)).max(em(60.0)));
            text(ctx, x, cy, &label, type_size::XS, Weight::Regular, color);
            let bx = x + width(&label, type_size::XS, Weight::Regular) + em(12.0);
            let (mm, k, off) = (mail.clone(), *k, !c.off);
            area(ctx, Rect::new(bx, cy - em(11.0), bw, em(22.0)), t.bg_window(), move || mm.private_off(k, off));
            text(ctx, bx + em(8.0), cy, b, type_size::XS, Weight::Medium, t.text_primary());
            ctx.pop();
        }
        Item::CardTitle(k) | Item::CardLine(k, _) => {
            let Some(c) = s.msgs[*k].body.as_ref().and_then(|b| b.card.as_ref()) else { return };
            let last = matches!(item, Item::CardLine(_, i) if *i + 1 == c.fields.len());
            let top = matches!(item, Item::CardTitle(_));
            // One panel over the lines: rounded at its ends, an accent at its left.
            let (py, ph) = (if top { em(4.0) } else { 0.0 }, lh - if top { em(4.0) } else { 0.0 } - if last { em(4.0) } else { 0.0 });
            rect(ctx, Rect::new(x, py, tw, ph), t.bg_window());
            rect(ctx, Rect::new(x, py, 3.0, ph), t.accent_mark());
            match item {
                Item::CardTitle(_) => {
                    let kind = c.kind.label().to_uppercase();
                    let kw = width(&kind, type_size::XS, Weight::Semibold);
                    text(ctx, x + em(14.0), cy, &kind, type_size::XS, Weight::Semibold, t.text_tertiary());
                    text(ctx, x + em(24.0) + kw, cy, &fit(&c.title, type_size::SM, Weight::Semibold, tw - kw - em(36.0)), type_size::SM, Weight::Semibold, t.text_primary());
                }
                Item::CardLine(_, i) => {
                    let (f, v) = &c.fields[*i];
                    let lw = em(88.0);
                    text(ctx, x + em(14.0), cy, f.label(), type_size::XS, Weight::Regular, t.text_secondary());
                    text(ctx, x + em(14.0) + lw, cy, &fit(v, type_size::SM, Weight::Regular, tw - lw - em(28.0)), type_size::SM, Weight::Regular, t.text_primary());
                }
                _ => {}
            }
        }
        Item::Lane(k) => {
            use mail_engine::lanes::LaneKind;
            let m = &s.msgs[*k];
            let Some((lane, why)) = &m.lane else { return };
            let label = format!("In {}: {why}", lane.label());
            let others: Vec<LaneKind> = LaneKind::ALL.into_iter().filter(|l| l != lane).collect();
            let names: Vec<String> = others.iter().map(|l| format!("Always {}", l.label())).collect();
            let bw: f32 = names.iter().map(|l| width(l, type_size::XS, Weight::Medium) + em(22.0)).sum();
            let label = fit(&label, type_size::XS, Weight::Regular, (tw - bw - em(12.0)).max(em(60.0)));
            text(ctx, x, cy, &label, type_size::XS, Weight::Regular, t.text_secondary());
            let mut bx = x + width(&label, type_size::XS, Weight::Regular) + em(12.0);
            for (l, name) in others.into_iter().zip(&names) {
                let lw = width(name, type_size::XS, Weight::Medium) + em(16.0);
                let (mm, k) = (mail.clone(), *k);
                area(ctx, Rect::new(bx, cy - em(11.0), lw, em(22.0)), t.bg_window(), move || mm.always_lane(k, l));
                text(ctx, bx + em(8.0), cy, name, type_size::XS, Weight::Medium, t.text_primary());
                ctx.pop();
                bx += lw + em(6.0);
            }
        }
        Item::List(k) | Item::Screener(k) => {
            let m = &s.msgs[*k];
            let (label, buttons): (String, Vec<(&str, Box<dyn Fn()>)>) = if matches!(item, Item::Screener(_)) {
                let (a, b) = (mail.clone(), mail.clone());
                let k = *k;
                ("New sender: their mail waits here until you say".into(), vec![("Accept", Box::new(move || a.screen(k, true)) as Box<dyn Fn()>), ("Refuse", Box::new(move || b.screen(k, false)))])
            } else {
                let Some(l) = &m.list else { return };
                use mail_store::senders::list;
                let k = *k;
                let (a, b) = (mail.clone(), mail.clone());
                match (l.state, &m.list_note) {
                    (_, Some(n)) => (n.clone(), Vec::new()),
                    (list::BLOCKED, None) => (format!("{} is blocked: its mail goes to Trash", l.name), vec![("Unblock", Box::new(move || a.block_list(k, false)) as Box<dyn Fn()>)]),
                    (list::UNSUBSCRIBED, None) => (format!("Unsubscribed from {}", l.name), vec![("Block future mail from this list", Box::new(move || a.block_list(k, true)) as Box<dyn Fn()>)]),
                    _ if l.how.is_some() => (format!("From the list {}", l.name), vec![("Unsubscribe", Box::new(move || a.unsubscribe(k)) as Box<dyn Fn()>), ("Block", Box::new(move || b.block_list(k, true)))]),
                    _ => (format!("From the list {}", l.name), vec![("Block", Box::new(move || a.block_list(k, true)) as Box<dyn Fn()>)]),
                }
            };
            let bw: f32 = buttons.iter().map(|(l, _)| width(l, type_size::XS, Weight::Medium) + em(22.0)).sum();
            let label = fit(&label, type_size::XS, Weight::Regular, (tw - bw - em(12.0)).max(em(60.0)));
            text(ctx, x, cy, &label, type_size::XS, Weight::Regular, t.text_secondary());
            let mut bx = x + width(&label, type_size::XS, Weight::Regular) + em(12.0);
            for (l, on) in buttons {
                let lw = width(l, type_size::XS, Weight::Medium) + em(16.0);
                area(ctx, Rect::new(bx, cy - em(11.0), lw, em(22.0)), t.bg_window(), on);
                text(ctx, bx + em(8.0), cy, l, type_size::XS, Weight::Medium, t.text_primary());
                ctx.pop();
                bx += lw + em(6.0);
            }
        }
        Item::New => {
            let label = "New since you last looked";
            let lw = width(label, type_size::XS, Weight::Semibold);
            rect(ctx, Rect::new(x, cy, (tw - lw) / 2.0 - em(8.0), 1.0), t.accent_mark());
            text(ctx, x + (tw - lw) / 2.0, cy, label, type_size::XS, Weight::Semibold, t.accent_fg());
            rect(ctx, Rect::new(x + (tw + lw) / 2.0 + em(8.0), cy, (tw - lw) / 2.0 - em(8.0), 1.0), t.accent_mark());
        }
        Item::Text { depth, spans } => {
            for d in 0..*depth {
                rect(ctx, Rect::new(x + d as f32 * quote_w() + 2.0, 0.0, 2.0, lh), t.border_strong());
            }
            let mut tx = x + *depth as f32 * quote_w();
            let color = if *depth > 0 { t.text_secondary() } else { t.text_primary() };
            for (s, link) in spans {
                let id = text(ctx, tx, cy, s, type_size::MD, Weight::Regular, if link.is_some() { t.accent_fg() } else { color });
                let span_width = width(s, type_size::MD, Weight::Regular);
                if let Some(url) = link {
                    // Text normally uses intrinsic width for painting. A
                    // pointer target needs an explicit width for hit testing.
                    if let Some(Node::Text { rect, .. }) = ctx.tree.get_mut(id) {
                        rect.size.w = span_width;
                    }
                    let (url, mm) = (url.clone(), mail.clone());
                    ctx.on_click(id, move || mm.link(&url));
                }
                tx += span_width;
            }
        }
        Item::Fold { msg, quoted, shown } => {
            let label = match (quoted, shown) {
                (true, false) => "Show quoted text",
                (true, true) => "Hide quoted text",
                (false, false) => "Show signature",
                (false, true) => "Hide signature",
            };
            let lw = width(label, type_size::XS, Weight::Medium) + em(16.0);
            let (mm, k, q) = (mail.clone(), *msg, *quoted);
            area(ctx, Rect::new(x, cy - em(11.0), lw, em(22.0)), t.bg_window(), move || mm.unfold(k, q));
            text(ctx, x + em(8.0), cy, label, type_size::XS, Weight::Medium, t.text_secondary());
            ctx.pop();
        }
        Item::ShowHtml(k) => {
            let label = "Show this message";
            let lw = width(label, type_size::XS, Weight::Medium) + em(16.0);
            let (mm, k) = (mail.clone(), *k);
            area(ctx, Rect::new(x, cy - em(11.0), lw, em(22.0)), t.bg_window(), move || mm.frame(k));
            text(ctx, x + em(8.0), cy, label, type_size::XS, Weight::Medium, t.text_secondary());
            ctx.pop();
        }
        Item::Pictures(k) => {
            let Some(b) = s.msgs[*k].body.as_ref() else { return };
            if b.loading {
                text(ctx, x, cy, "Loading pictures…", type_size::XS, Weight::Regular, t.text_secondary());
                return;
            }
            let n = b.remote;
            let label = if n == 1 { "1 picture not loaded".to_string() } else { format!("{n} pictures not loaded") };
            text(ctx, x, cy, &label, type_size::XS, Weight::Regular, t.text_secondary());
            let mut bx = x + width(&label, type_size::XS, Weight::Regular) + em(12.0);
            let mut button = |ctx: &mut Ctx, l: &str, always: bool| {
                let lw = width(l, type_size::XS, Weight::Medium) + em(16.0);
                let (mm, k) = (mail.clone(), *k);
                area(ctx, Rect::new(bx, cy - em(11.0), lw, em(22.0)), t.bg_window(), move || mm.load_pictures(k, always));
                text(ctx, bx + em(8.0), cy, l, type_size::XS, Weight::Medium, t.text_primary());
                ctx.pop();
                bx += lw + em(6.0);
            };
            button(ctx, "Load pictures", false);
            // Only a verified sender can be trusted with "always" (§7.4).
            if s.msgs[*k].sender.check == Check::Verified {
                button(ctx, "Always for this sender", true);
            }
        }
        Item::File { msg, i } => {
            let Some(f) = s.msgs[*msg].body.as_ref().and_then(|b| b.files.get(*i)) else { return };
            let (k, i) = (*msg, *i);
            // The buttons at the right: Save, Open, Quick look.
            let mut bx = x + tw;
            let mut button = |ctx: &mut Ctx, l: &str, on: Box<dyn Fn()>| {
                let lw = width(l, type_size::XS, Weight::Medium) + em(16.0);
                bx -= lw;
                let id = ctx.push(Node::Rect { rect: Rect::new(bx, cy - em(11.0), lw, em(22.0)), fill: t.bg_window(), radius: 5.0 });
                if ctx.is_hovered(id) || ctx.is_pressed(id) {
                    let c = if ctx.is_pressed(id) { t.state_pressed() } else { t.state_hover() };
                    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                        *fill = c;
                    }
                }
                ctx.on_click(id, on);
                text(ctx, bx + em(8.0), cy, l, type_size::XS, Weight::Medium, t.text_primary());
                ctx.pop();
                bx -= em(6.0);
            };
            let mm = mail.clone();
            button(ctx, "Save", Box::new(move || mm.save_file(k, i)));
            if f.can_open {
                let mm = mail.clone();
                if mail_engine::attachments::CopyKind::from_mime(f.mime).is_some() {
                    let m = mail.clone();
                    button(ctx, "Open sanitized copy", Box::new(move || m.sanitize_file(k, i, pergola::clipboard::current_activation())));
                }
                button(ctx, "Open with…", Box::new(move || mm.ask_open_with(k, i)));
                let mm = mail.clone();
                button(ctx, "Open", Box::new(move || mm.open_file(k, i, pergola::clipboard::current_activation())));
            }
            if !matches!(f.look, crate::files::Look::No(_)) {
                let mm = mail.clone();
                button(ctx, "Quick look", Box::new(move || mm.look_file(k, i)));
            }
            let (glyph, gc) = if f.warn.is_some() { (phosphor::WARNING, t.warning_fg()) } else { (f.icon, t.text_secondary()) };
            pergola::widgets::Glyph::new(glyph).size(type_size::LG).color(gc).at(x, cy - em(type_size::LG) * 0.75).emit(ctx);
            let nx = x + em(26.0);
            let room = bx - nx - em(8.0);
            let name = fit(&f.name, type_size::SM, Weight::Medium, room * 0.6);
            let nw = width(&name, type_size::SM, Weight::Medium);
            text(ctx, nx, cy, &name, type_size::SM, Weight::Medium, t.text_primary());
            let (said, c) = match &f.warn {
                Some(w) => (w.clone(), t.warning_fg()),
                None => (f.words.clone(), t.text_secondary()),
            };
            text(ctx, nx + nw + em(8.0), cy, &fit(&said, type_size::XS, Weight::Regular, room - nw - em(8.0)), type_size::XS, Weight::Regular, c);
        }
        Item::VisualCopyNote { slides } => {
            let note = if *slides { "Slide images omit speaker notes. Search and text selection are lost." } else { "PDF and Office copies are page images. Search and text selection are lost." };
            text(ctx, x, cy, note, type_size::XS, Weight::Regular, t.text_primary());
        }
        Item::Gap => {}
    }
}
