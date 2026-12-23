//! `atrium-mail`: Mail's window over the engine's store (mail.md §15.2).
//! It reads what sync has stored; HTML bodies are drawn by a jailed
//! doc-viewer in a slot, and remote pictures, only when asked, come
//! through Mail's own Nuntius fetcher (§7.4; the manifest holds
//! `net-fetch`). Each message being written has a compose window of its
//! own (§9.1); `mailto:` links from other apps arrive on the document
//! channel and open one. The separate engine and sync processes come in
//! later milestones (§16).
//!
//! Environment:
//!   MAIL_STORE        [$HOME/.local/share/atrium-mail] the engine's store
//!   MAIL_PARSE_JAIL   [mail-parse-jail beside this program] the parse jail
//!   MAIL_SYNC_WORKER  [the app's `sync` worker, else mail-sync-worker beside
//!                     this program, else in this process] where IMAP runs
//!   MAIL_TRACE        print the window's state after each change (VM gates)

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::io::Seek;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use atrium_mail::compose::{ComposeView, Composer, Done};
use atrium_mail::view::FileAct;
use atrium_mail::MailView;
use mail_engine::{Engine, Parser};
use mail_store::Store;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

#[path = "atrium-mail/invitation.rs"]
mod invitation;
mod thumbnails;
mod sanitized;
#[cfg(feature = "legacy-smime-integration")]
#[path = "atrium-mail/legacy_preview.rs"]
mod legacy_preview;

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Bytes as an anonymous file for the doc-viewer, read from the start.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn anon(bytes: &[u8]) -> std::io::Result<File> {
    // SAFETY: static NUL-terminated name `"mail"` passed to `memfd_create`.
    let fd = unsafe { libc::memfd_create(c"mail".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` is a freshly created owned descriptor from `memfd_create`.
    let mut f = unsafe { File::from_raw_fd(fd) };
    f.write_all(bytes)?;
    f.rewind()?;
    Ok(f)
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn anon(_bytes: &[u8]) -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "anonymous memfd requires FreeBSD or Linux",
    ))
}

/// The doc-viewer showing a message's HTML body.
struct Frame {
    msg: u64,
    doc: atrium_mail::view::Doc,
    embed: limen::proto::EmbedId,
    dark: bool,
}

/// Remote pictures (§7.4) are fetched on a thread of their own, through a
/// fetcher started the first time they are asked for: (message, what to
/// fetch) in, (message, what came whole) out.
struct Loader {
    jobs: mpsc::Sender<(u64, Vec<(String, String)>)>,
    done: mpsc::Receiver<(u64, Vec<(String, Vec<u8>)>)>,
}

fn loader() -> Loader {
    let (jobs, rx) = mpsc::channel::<(u64, Vec<(String, String)>)>();
    let (tx, done) = mpsc::channel();
    std::thread::spawn(move || {
        let mut fetcher: Option<(nuntius::Client, nuntius::launch::FetcherGuard)> = None;
        for (msg, want) in rx {
            if fetcher.as_ref().is_some_and(|(_, g)| g.exited()) {
                fetcher = None;
            }
            if fetcher.is_none() {
                match nuntius::launch::open() {
                    Ok(f) => fetcher = Some(f.into_parts()),
                    Err(e) => eprintln!("atrium-mail: no fetcher for pictures: {e}"),
                }
            }
            let got = match fetcher.as_mut() {
                Some((c, _)) => mail_engine::pictures::fetch(c, &want),
                None => Vec::new(),
            };
            if tx.send((msg, got)).is_err() {
                break;
            }
        }
    });
    Loader { jobs, done }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Posts to Praeco (§12) from a thread of their own (praecod may be slow or
/// absent; Mail never waits on it). Remembers which post was for which
/// message, to withdraw it when read elsewhere, and replaces the last
/// "while you were away" summary rather than stacking another.
///
/// A one-message post has Archive, Mark read and Reply (tabula.md §5.5);
/// a press comes back on the receiver as (message, action), heard by a
/// listener opened at start, so a press that started Mail isn't lost.
fn notifications() -> (mpsc::Sender<mail_engine::notify::Post>, mpsc::Receiver<(u64, String, u64)>) {
    use mail_engine::notify::Post;
    use praeco::proto::urgency;
    let (tx, rx) = mpsc::channel::<Post>();
    let sock = praeco::client::socket();
    let (acted_tx, acted) = mpsc::channel();
    {
        let sock = sock.clone();
        std::thread::spawn(move || {
            let mut said = false;
            loop {
                match praeco::client::Listener::connect(&sock) {
                    Ok(mut l) => loop {
                        match l.next(Duration::from_secs(60)) {
                            Ok(Some(a)) => {
                                if let Some((msg, verb)) = mail_engine::notify::action_of(&a.action) {
                                    if acted_tx.send((msg, verb.to_string(), a.id)).is_err() {
                                        return;
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    },
                    Err(e) if !said => {
                        eprintln!("atrium-mail: notification buttons: {e}");
                        said = true;
                    }
                    Err(_) => {}
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }
    std::thread::spawn(move || {
        let mut by_msg: std::collections::HashMap<u64, u64> = Default::default();
        let mut summary: Option<u64> = None;
        let mut said = false;
        for p in rx {
            let r = match p {
                Post::One { msg, title, body } => {
                    let actions = mail_engine::notify::actions_for(msg);
                    let actions: Vec<(&str, &str)> = actions.iter().map(|(i, l)| (i.as_str(), *l)).collect();
                    praeco::client::post_with_actions(&sock, urgency::NORMAL, &title, &body, &actions).map(|id| {
                        by_msg.insert(msg, id);
                    })
                }
                Post::Group { title, body } => praeco::client::post(&sock, urgency::NORMAL, &title, &body).map(|_| ()),
                Post::Review { title, body } | Post::Week { title, body } => praeco::client::post(&sock, urgency::LOW, &title, &body).map(|_| ()),
                Post::Summary { title, body } => {
                    if let Some(old) = summary.take() {
                        let _ = praeco::client::withdraw(&sock, old);
                    }
                    praeco::client::post(&sock, urgency::LOW, &title, &body).map(|id| summary = Some(id))
                }
                Post::Withdraw { msg } => match by_msg.remove(&msg) {
                    Some(id) => praeco::client::withdraw(&sock, id),
                    None => Ok(()),
                },
            };
            if let Err(e) = r {
                if !said {
                    eprintln!("atrium-mail: notifications: {e}");
                    said = true;
                }
            }
        }
    });
    (tx, acted)
}

/// Hand the doc-viewer pictures by resource id (before `Load`, for its
/// first layout; after, it lays out again).
fn provide(embeds: &std::rc::Rc<std::cell::RefCell<pergola::embed::Embeds>>, e: limen::proto::EmbedId, pictures: &[(String, Vec<u8>)]) -> Result<(), String> {
    use limen::doc_viewer::ToChild;
    for (id, bytes) in pictures {
        let f = anon(bytes).map_err(|e| e.to_string())?;
        embeds.borrow_mut().send_fd(e, ToChild::Provide { id: id.clone() }.encode(), f.as_fd()).map_err(|e| format!("{e:?}"))?;
    }
    Ok(())
}

/// Ask for a doc-viewer in the frame slot and hand it the document: its
/// pictures first (`Provide`: the message's own, and remote ones already
/// loaded), then the HTML (`Load`).
fn show(embeds: &std::rc::Rc<std::cell::RefCell<pergola::embed::Embeds>>, token: [u8; 16], slot: pergola::slot::SlotKey, doc: &mail_schema::Document, remote: &[(String, Vec<u8>)], dark: bool) -> Result<limen::proto::EmbedId, String> {
    use limen::doc_viewer::{DocKind, ToChild};
    let e = embeds.borrow_mut().request("doc-viewer", token, slot).map_err(|e| format!("{e:?}"))?;
    let send = || -> Result<(), String> {
        provide(embeds, e, &doc.pictures)?;
        provide(embeds, e, remote)?;
        let f = anon(doc.html.as_bytes()).map_err(|e| e.to_string())?;
        embeds.borrow_mut().send_fd(e, ToChild::Load { kind: DocKind::Html, base: String::new(), dark }.encode(), f.as_fd()).map_err(|e| format!("{e:?}"))
    };
    if let Err(err) = send() {
        let _ = embeds.borrow_mut().detach_embed(e);
        return Err(err);
    }
    Ok(e)
}

/// Quick look (§8.1): the attachment in a viewer in the look slot, handed
/// over as a sealed read-only memory file (never a file on disk).
fn look(embeds: &std::rc::Rc<std::cell::RefCell<pergola::embed::Embeds>>, engine: &Engine, token: [u8; 16], msg: u64, f: &atrium_mail::files::File, dark: bool) -> Result<limen::proto::EmbedId, String> {
    let atrium_mail::files::Look::Viewer { role, mime } = f.look else { return Err("no viewer for this".into()) };
    let a = engine.attachment(msg, &f.which).map_err(|e| format!("couldn't read it: {e}"))?;
    let fd = atrium_mail::files::sealed(&a.bytes).map_err(|e| e.to_string())?;
    drop(a);
    let load = match role {
        "doc-viewer" => {
            let kind = if mime.starts_with("image/") { limen::doc_viewer::DocKind::Picture } else { limen::doc_viewer::DocKind::Html };
            limen::doc_viewer::ToChild::Load { kind, base: String::new(), dark }.encode()
        }
        "pdf-viewer" => limen::pdf_viewer::ToChild::Load { dark }.encode(),
        _ => limen::media_player::ToChild::Load { source: limen::media_player::Source::Fd, mime: mime.into(), growing: false }.encode(),
    };
    let asked = embeds.borrow_mut().request(role, token, atrium_mail::view::LOOK_SLOT);
    let e = asked.map_err(|e| match e {
        limen::client::Error::Refused(limen::proto::refusal::NO_PROVIDER) => "No app is set to show these".to_string(),
        limen::client::Error::Refused(limen::proto::refusal::LAUNCH_FAILED) => "The viewer didn't start".to_string(),
        limen::client::Error::Refused(n) => format!("The viewer was refused (Limen {n})"),
        limen::client::Error::Io(e) => format!("Limen: {e}"),
    })?;
    let sent = embeds.borrow_mut().send_fd(e, load, fd.as_fd());
    if let Err(err) = sent {
        let _ = embeds.borrow_mut().detach_embed(e);
        return Err(format!("{err:?}"));
    }
    Ok(e)
}

/// A message as a PDF on `paper`, made on a thread of its own (text only:
/// the HTML stays in the doc-viewer's jail; its text is what prints).
fn message_pdf(ask: &atrium_mail::view::PrintAsk, paper: pergola::print::Paper) -> mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, rx) = mpsc::channel();
    let ask = ask.clone();
    std::thread::spawn(move || {
        use officina_pdf::Plain;
        let mut blocks = vec![Plain::Heading(&ask.subject), Plain::Text(&ask.head), Plain::Text(""), Plain::Text(&ask.text)];
        let attachments = ask.attachments.join("\n");
        if !attachments.is_empty() {
            blocks.extend([Plain::Text(""), Plain::Heading("Attachments (names only)"), Plain::Text(&attachments)]);
        }
        let r = officina_pdf::plain(&ask.subject, &blocks, paper.w_pt, paper.h_pt);
        let _ = tx.send(r.map_err(|e| e.to_string()));
    });
    rx
}

/// A compose window and its state.
struct ComposeWin {
    raise_after_paint: Option<u64>,
    win: Window,
    app: App<ComposeView>,
    c: Composer,
    size: pergola::Mutable<(f32, f32)>,
    /// The doc-viewer showing the original under a reply or forward.
    quote: Option<limen::proto::EmbedId>,
    /// The original couldn't be shown; not asked again.
    quote_failed: bool,
    /// The system picker, while files are attached.
    attach: Option<limen::proto::EmbedId>,
    /// Contacts' picker, and the recipient field it fills.
    people: Option<(limen::proto::EmbedId, usize)>,
    /// To, Cc and Bcc typed in Contacts' `contact-field` slots, once asked.
    fields: [Option<limen::proto::EmbedId>; 3],
    /// A field slot was refused once: Mail's own fields from then on.
    fields_refused: bool,
}

/// Open a compose window for `c` (`draft`: the stored draft it continues).
fn compose_window(engine: &Rc<Engine>, embeds: Option<&Rc<std::cell::RefCell<pergola::embed::Embeds>>>, c: mail_engine::compose::Compose, draft: Option<u64>) -> std::io::Result<ComposeWin> {
    let title = if c.draft.subject.trim().is_empty() { "New message".to_string() } else { c.draft.subject.clone() };
    let mut win = Window::open(&WindowDesc::new(&title, SizeSpec::Fixed(760, 640)))?;
    if let Some(e) = embeds {
        win.set_slot_binder(pergola::embed::Embeds::binder(e));
    }
    let dirty = Arc::new(AtomicBool::new(true));
    let k = Composer::new(engine.clone(), c, draft, dirty.clone(), now);
    // Sign with a token (S/MIME) when Sigillum is here; it says whether
    // Mail may.
    let socket = std::env::var("SIGILLUM_SOCKET").unwrap_or_else(|_| sigillum_proto::client::SOCKET.into());
    if std::path::Path::new(&socket).exists() {
        *k.signer.borrow_mut() = Some(atrium_mail::signing::through_sigillum(socket));
    }
    let view = ComposeView::new(k.clone(), (win.width, win.height));
    let size = view.size.clone();
    Ok(ComposeWin { raise_after_paint: None, win, app: App::new_with_flag(view, dirty), c: k, size, quote: None, quote_failed: false, attach: None, people: None, fields: [None; 3], fields_refused: false })
}

/// The settings window and Arca's password field in it.
struct SettingsWin {
    win: Window,
    app: App<atrium_mail::settings::SettingsView>,
    s: atrium_mail::settings::Settings,
    size: pergola::Mutable<(f32, f32)>,
    /// Arca's field, while an account is being added.
    cred: Option<limen::proto::EmbedId>,
    microsoft: Option<(limen::proto::EmbedId, [u8; 16])>,
    smime: Option<(limen::proto::EmbedId, Option<Instant>)>,
    next_ask: Instant,
}

fn settings_window(engine: &Rc<Engine>, embeds: Option<&Rc<std::cell::RefCell<pergola::embed::Embeds>>>) -> std::io::Result<SettingsWin> {
    let mut win = Window::open(&WindowDesc::new("Mail Settings", SizeSpec::Fixed(1040, 720)))?;
    if let Some(e) = embeds {
        win.set_slot_binder(pergola::embed::Embeds::binder(e));
    }
    let dirty = Arc::new(AtomicBool::new(true));
    let s = atrium_mail::settings::Settings::new(engine.clone(), dirty.clone(), atrium_mail::accounts::arca_socket());
    let view = atrium_mail::settings::SettingsView::new(s.clone(), (win.width, win.height));
    let size = view.size.clone();
    Ok(SettingsWin { win, app: App::new_with_flag(view, dirty), s, size, cred: None, microsoft: None, smime: None, next_ask: Instant::now() })
}

/// The drafts whose windows were open, so a crash or a restart opens them
/// again (`open-drafts` in the store's folder, one id per line).
fn remember_open(store_dir: &std::path::Path, wins: &[ComposeWin]) {
    let ids: Vec<String> = wins.iter().filter_map(|w| w.c.ui.get_cloned().draft_id).map(|i| i.to_string()).collect();
    let _ = std::fs::write(store_dir.join("open-drafts"), ids.join("\n"));
}

/// `mailto:` links from Monstrator, read on a thread (§9.1).
fn links() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || loop {
        let mut ch = match atrium_open::Channel::connect() {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(e) => {
                eprintln!("atrium-mail: the document channel: {e}");
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        loop {
            match ch.recv_any(None) {
                // From another persona too: a draft holds nothing of either.
                Ok(Some(atrium_open::Message::Link(url) | atrium_open::Message::Crossed { url, .. })) if url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("mailto:")) => {
                    if tx.send(url).is_err() {
                        return;
                    }
                }
                Ok(Some(atrium_open::Message::Link(_) | atrium_open::Message::Crossed { .. })) => eprintln!("atrium-mail: a link refused: not a mailto: link"),
                Ok(Some(atrium_open::Message::File(_))) => eprintln!("atrium-mail: a file on the document channel: Mail opens none"),
                Ok(None) => {}
                Err(e) => {
                    eprintln!("atrium-mail: the document channel: {e}");
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    });
    rx
}

/// Recipient fields' names for the log (counts only, never addresses).
const FIELD_NAMES: [&str; 3] = ["To", "Cc", "Bcc"];

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--check-gamemode-sync") {
        let sock = atrium_mail::accounts::moderamen_status_sock();
        let periodic = atrium_mail::accounts::should_run_sync_pass(
            atrium_mail::accounts::SyncTrigger::PeriodicTimer,
            &sock,
        );
        let user_now = atrium_mail::accounts::should_run_sync_pass(
            atrium_mail::accounts::SyncTrigger::UserNow,
            &sock,
        );
        println!("periodic_allowed={periodic} user_allowed={user_now}");
        return;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let store_dir = std::env::var_os("MAIL_STORE").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share/atrium-mail"));
    let jail = std::env::var_os("MAIL_PARSE_JAIL").map(PathBuf::from).unwrap_or_else(|| {
        std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("mail-parse-jail"))).unwrap_or_else(|| PathBuf::from("mail-parse-jail"))
    });
    // Off Atrium (no installed manifest), IMAP still runs in a process of
    // its own when the worker's program is beside this one. Set before any
    // thread starts.
    if std::env::var_os("MAIL_SYNC_WORKER").is_none() && !atrium_worker::Workers::get().is_ok_and(|w| w.has(mail_engine::accounts::SYNC_WORKER)) {
        if let Some(w) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("mail-sync-worker"))).filter(|p| p.exists()) {
            std::env::set_var("MAIL_SYNC_WORKER", w);
        }
    }
    let store = match Store::open(&store_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("atrium-mail: store {}: {e}", store_dir.display());
            std::process::exit(1);
        }
    };
    #[cfg(feature = "legacy-smime-integration")]
    let mut legacy_preview = atrium_mail::settings::synthetic_legacy_sheet().then(|| {
        let fixture = legacy_preview::PreviewFixture::reopen(&store).expect("open synthetic preview")?;
        assert!(fixture.still_unread().expect("check seeded preview"));
        Some(fixture)
    }).flatten();
    // A crash after the confirmation or after Arca's acknowledgment must
    // resume even if the person never opens Settings again.
    match store.account_lifecycles() {
        Ok(records) => {
            let pending: Vec<_> = records.into_iter().filter_map(|(id, phase)|
                (!matches!(phase, mail_store::removal::Lifecycle::Enrolled(_))).then_some(id)
            ).collect();
            if !pending.is_empty() {
                let store = store.clone();
                std::thread::spawn(move || {
                    let path = atrium_mail::accounts::arca_socket();
                    for id in pending {
                        if let Err(e) = atrium_mail::accounts::resume_removal(&store, &path, id) {
                            eprintln!("atrium-mail: account {id} removal pending: {e}");
                        }
                    }
                });
            }
        }
        Err(e) => eprintln!("atrium-mail: could not read pending account removals: {e}"),
    }
    // Sync and sends run on a thread of their own with their own engine
    // over the same store; every connection is an Arca courier.
    let at_rest = atrium_mail::at_rest::app_data();
    let syncer = atrium_mail::accounts::start(store.clone(), jail.clone(), mail_engine::smime::system_roots(), Arc::new(atrium_mail::accounts::Couriers { socket: atrium_mail::accounts::courierd_socket() }), at_rest);
    invitation::start_updates(store.clone(), Parser { program: jail.clone() });
    let mut thumbnails = thumbnails::Thumbnails::start(store.clone(), Parser { program: jail.clone() });
    let mut engine = Engine::new(store, Parser { program: jail });
    // Senders whose key couldn't be fetched at arrival are checked again on opening.
    engine.set_dns(Box::new(atrium_mail::accounts::NuntiusDns::default()));
    let engine = Rc::new(engine);
    // A send Mail was in the middle of when it stopped may have gone: it
    // waits for the person instead of going twice.
    match engine.recover_sends() {
        Ok(0) => {}
        Ok(n) => eprintln!("atrium-mail: {n} message(s) may not have been sent; they wait in the outbox"),
        Err(e) => eprintln!("atrium-mail: outbox: {e}"),
    }
    // A store from before the address book fills it from Sent once.
    if let Err(e) = engine.people_from_sent() {
        eprintln!("atrium-mail: address book: {e}");
    }
    let loads = loader();
    let incoming = links();

    let mut win = match Window::open(&WindowDesc::new("Mail", SizeSpec::Fixed(1280, 720))) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("atrium-mail: frescod: {e}");
            std::process::exit(1);
        }
    };
    // HTML bodies are drawn by a jailed doc-viewer in a slot (§7.3); without
    // limend Mail still reads plain text.
    let embeds = match pergola::embed::Embeds::connect() {
        Ok(e) => {
            win.set_slot_binder(pergola::embed::Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-mail: limend: {e:?}; HTML bodies won't show");
            None
        }
    };
    let mut frame: Option<Frame> = None;
    // The quick look viewer: which attachment it shows.
    let mut looked: Option<(u64, mail_schema::Which, limen::proto::EmbedId)> = None;
    // What became of Open and Save, from their threads.
    let (copy_tx, copy_results) = mpsc::channel();
    let mut converting = false;
    let mut retry_copy = None;
    let (file_done_tx, file_done) = mpsc::channel::<String>();
    // Open with…: the apps for an attachment, by its name.
    let (apps_tx, apps_done) = mpsc::channel::<(String, Result<Vec<(String, String, bool)>, String>)>();
    // One-press unsubscribes (§11.3): each a POST through a fetcher of its
    // own, on a thread; (message, what came of it) back.
    let (unsub_tx, unsub_done) = mpsc::channel::<(u64, Result<(), String>)>();
    // The picker up for a Save: its embed, and what it saves.
    let mut saving: Option<(limen::proto::EmbedId, u64, atrium_mail::files::File)> = None;
    // The picker up for an export (§6.5): its embed, and what goes in the file.
    let mut exporting: Option<(limen::proto::EmbedId, atrium_mail::view::ExportAsk)> = None;
    // The picker up for an import (§6.5): its embed, the folder and its
    // name; what came of it, from its thread (then mail syncs).
    let mut importing: Option<(limen::proto::EmbedId, mail_store::FolderId, String)> = None;
    let (imported_tx, imported) = mpsc::channel::<(String, bool)>();
    // A message the viewer couldn't be asked for, not asked again.
    let mut failed: Option<u64> = None;
    // Printing a message: what prints, its PDF being made (and whether
    // that answers the sheet's Relayout), and the print sheet once up.
    let mut print_ask: Option<atrium_mail::view::PrintAsk> = None;
    let mut print_pdf: Option<(mpsc::Receiver<Result<Vec<u8>, String>>, bool)> = None;
    let mut printing: Option<pergola::print::Printing> = None;
    let dirty = Arc::new(AtomicBool::new(true));
    let view = MailView::new(engine.clone(), dirty.clone(), (win.width, win.height), now);
    let mail = view.mail.clone();
    let arca_socket = atrium_mail::accounts::arca_socket();
    let cert_socket = arca_socket.clone();
    *mail.oaep_certificates.borrow_mut() = Some(std::rc::Rc::new(move || {
        atrium_mail::accounts::smime_certificates(&cert_socket)
    }));
    *mail.oaep_unwrapper.borrow_mut() = Some(std::rc::Rc::new(move |fingerprint, wrapped| {
        atrium_mail::accounts::unwrap_smime(&arca_socket, fingerprint, wrapped)
    }));
    let mut app = App::new_with_flag(view, dirty);
    let trace = std::env::var_os("MAIL_TRACE").is_some();
    let mut last = String::new();
    let mut refreshed = Instant::now();
    let (reviewed, responses) = mpsc::channel();
    let mut invite_pending = false;
    let mut response_window: Option<invitation::ResponseWindow> = None;
    let mut composes: Vec<ComposeWin> = Vec::new();
    // Drafts whose windows were open last time open again.
    let reopen: Vec<u64> = std::fs::read_to_string(store_dir.join("open-drafts")).unwrap_or_default().lines().filter_map(|l| l.trim().parse().ok()).collect();
    for (account, _) in engine.store.accounts().unwrap_or_default() {
        for (id, d) in engine.drafts(account).unwrap_or_default() {
            if reopen.contains(&id) {
                mail.open_draft(account, id, d);
            }
        }
    }
    // With no account yet, the settings window opens to add one.
    let mut settings: Option<SettingsWin> = None;
    if engine.configured().is_empty() {
        mail.ask_settings();
    }
    let mut notifier = mail_engine::notify::Notifier::new();
    let (notes, pressed) = notifications();
    // Which persona this instance is (personas.md §3), from portcullisd:
    // a named one (Work) points out recipients outside the company (§9.1).
    let persona: Arc<std::sync::Mutex<Option<Option<String>>>> = Default::default();
    {
        let persona = persona.clone();
        std::thread::spawn(move || {
            let p = atrium_mail::files::persona().unwrap_or_else(|e| {
                eprintln!("atrium-mail: which persona: {e}");
                None
            });
            *persona.lock().unwrap() = Some(p);
        });
    }
    let mut persona_known: Option<Option<String>> = None;
    let mut refused_told = false;
    let mut ticked = Instant::now();
    loop {
        // Mail hears j/k and the arrows before the list does, so a move of
        // the cursor doesn't also scroll the list.
        let first = |ev: &fresco_client::Event| {
            // A key's activation token is its press (Enter on the link bar).
            let activation = match ev {
                fresco_client::Event::Key { pressed: true, activation, .. } if *activation != [0u8; 16] => Some(*activation),
                _ => None,
            };
            pergola::input::translate(ev).is_some_and(|e| mail.key(&e, activation))
        };
        let wait = if response_window.is_some() || !composes.is_empty() || settings.is_some() {
            16
        } else if thumbnails.pending() {
            50
        } else {
            250
        };
        match win.step_with(&mut app, Some(Duration::from_millis(wait)), first) {
            Ok(StepResult::Closed) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("atrium-mail: frescod: {e}");
                break;
            }
        }
        mail.set_size(win.width, win.height);
        if let Some((msg, press)) = mail.invitation_ask.borrow_mut().take() {
            if invite_pending || response_window.is_some() {
                mail.file_note("Finish the open invitation review first.".into());
            } else {
                match invitation::start_review(&engine, msg, press, reviewed.clone()) {
                    Ok(()) => invite_pending = true,
                    Err(e) => mail.file_note(e),
                }
            }
        }
        if let Ok((msg, blob, result)) = responses.try_recv() {
            invite_pending = false;
            match result.and_then(|reply| {
                reply
                    .map(|r| invitation::ResponseWindow::new(&engine, msg, blob, r))
                    .transpose()
            }) {
                Ok(w) => response_window = w,
                Err(e) => mail.file_note(e),
            }
        }
        if let Some(result) = response_window.as_mut().and_then(|w| w.tick(&engine)) {
            match result {
                invitation::Finished::Note(note) => mail.file_note(note),
                invitation::Finished::Review(msg, press) => {
                    match invitation::start_review(&engine, msg, press, reviewed.clone()) {
                        Ok(()) => invite_pending = true,
                        Err(e) => mail.file_note(e),
                    }
                }
            }
            response_window = None;
        }
        mail.poll_link();
        mail.tick();
        // Compose windows: links from other apps, replies, Undo of a send.
        while let Ok(url) = incoming.try_recv() {
            mail.mailto(&url);
        }
        if persona_known.is_none() {
            if let Some(p) = persona.lock().unwrap().take() {
                *mail.persona.borrow_mut() = p.clone();
                if let Some(sw) = &settings {
                    *sw.s.persona.borrow_mut() = p.clone();
                    sw.s.persona_known.set(true);
                }
                for cw in &composes {
                    cw.c.ui.set(atrium_mail::compose::ComposeUi { persona: p.clone(), ..cw.c.ui.get_cloned() });
                }
                persona_known = Some(p);
            }
        }
        // Only a compose created by this action may request its raise.
        let mut asked: Vec<_> = mail.take_composes().into_iter().map(|c| (c, None)).collect();
        for (msg, action, id) in pressed.try_iter() {
            mail.notification_action(msg, &action);
            asked.extend(mail.take_composes().into_iter().map(|c| (c, Some(id))));
        }
        let opened = !asked.is_empty();
        for ((c, draft), notification) in asked {
            match compose_window(&engine, embeds.as_ref(), c, draft) {
                Ok(mut w) => {
                    w.raise_after_paint = notification;
                    if let Some(Some(p)) = &persona_known {
                        w.c.ui.set(atrium_mail::compose::ComposeUi { persona: Some(p.clone()), ..w.c.ui.get_cloned() });
                    }
                    composes.push(w)
                }
                Err(e) => eprintln!("atrium-mail: a compose window: {e}"),
            }
        }
        let save = ticked.elapsed() > Duration::from_secs(1);
        if save {
            ticked = Instant::now();
        }
        let before = composes.len();
        composes.retain_mut(|cw| {
            let c = cw.c.clone();
            let key = |ev: &fresco_client::Event| {
                let activation = match ev {
                    fresco_client::Event::Key { pressed: true, activation, .. } if *activation != [0u8; 16] => Some(*activation),
                    _ => None,
                };
                pergola::input::translate(ev).is_some_and(|e| c.key(&e, activation))
            };
            match cw.win.step_with(&mut cw.app, Some(Duration::ZERO), key) {
                Ok(StepResult::Closed) => cw.c.close(),
                Ok(_) => {
                    if let Some(id) = cw.raise_after_paint.take() {
                        std::thread::spawn(move || {
                            if let Err(e) = praeco::client::raise(&praeco::client::socket(), id) {
                                eprintln!("atrium-mail: raising a reply: {e}");
                            }
                        });
                    }
                }
                Err(e) => {
                    eprintln!("atrium-mail: a compose window: {e}");
                    cw.c.close();
                }
            }
            cw.size.set((cw.win.width, cw.win.height));
            if save {
                cw.c.tick();
            }
            // Attach…: the system picker over the window, files to read.
            if cw.c.take_attach_ask() && cw.attach.is_none() {
                match (&embeds, cw.win.embed_token()) {
                    (Some(e), Some(token)) => {
                        let filter = limen::picker::Filter { multiple: true, title: "Attach files".into(), ..limen::picker::Filter::file() };
                        let asked = e.borrow_mut().request("picker", token, atrium_mail::compose::ATTACH_SLOT);
                        match asked.and_then(|id| e.borrow_mut().send(id, limen::picker::ToChild::Open(filter).encode()).map(|_| id)) {
                            Ok(id) => {
                                cw.attach = Some(id);
                                cw.c.set_attaching(true);
                            }
                            Err(err) => cw.c.ui.set(atrium_mail::compose::ComposeUi { error: Some(format!("The picker didn't open: {err:?}")), ..cw.c.ui.get_cloned() }),
                        }
                    }
                    _ => cw.c.ui.set(atrium_mail::compose::ComposeUi { error: Some("Attaching needs the system picker, which isn't running".into()), ..cw.c.ui.get_cloned() }),
                }
            }
            // Tab reached a field typed in Contacts: its child gets the keys
            // and lands on its first (or, going back, last) widget.
            if let Some((key, forward)) = cw.app.take_slot_entered() {
                let n = (0..3).find(|n| atrium_mail::compose::field_slot(*n) == key);
                if let (Some(e), Some(embed), Some(r)) = (&embeds, n.and_then(|n| cw.fields[n]), cw.app.slot_rect(key)) {
                    if let Err(err) = cw.win.focus_embed_at(r) { eprintln!("atrium-mail: frescod: {err}") }
                    let _ = e.borrow_mut().focus_in(embed, forward);
                }
            }
            // To, Cc and Bcc typed in Contacts (contacts.md §14), with Mail's
            // own people as suggestions; without Contacts, Mail's fields.
            // A slot only for a row on screen: Bcc once it is shown (C3e-L1).
            // Mail's people go to a slot once it is attached.
            let rows = if cw.c.ui.get_cloned().show_bcc { 3 } else { 2 };
            if !cw.fields_refused {
                if let (Some(e), Some(token)) = (&embeds, cw.win.embed_token()) {
                    let wanted: Vec<usize> = (0..rows).filter(|n| cw.fields[*n].is_none()).collect();
                    for n in wanted {
                        let ask = limen::contacts::ToChild::Field { kind: limen::contacts::Kind::Email, placeholder: String::new() };
                        // One borrow at a time: the request's borrow ends before the send's.
                        let asked = e.borrow_mut().request("contact-field", token, atrium_mail::compose::field_slot(n));
                        let asked = asked.and_then(|id| e.borrow_mut().send(id, ask.encode()).map(|_| id));
                        match asked {
                            Ok(id) => {
                                cw.fields[n] = Some(id);
                                cw.c.set_in_contacts(n, true);
                                eprintln!("atrium-mail: {} typed in Contacts' field", FIELD_NAMES[n]);
                            }
                            Err(err) => {
                                eprintln!("atrium-mail: recipients typed in Mail's own fields: {err:?}");
                                cw.fields_refused = true;
                                break;
                            }
                        }
                    }
                }
            }
            // Contacts beside a recipient field: Contacts' picker over the
            // window, on the press just made (limend spends it).
            if let Some(field) = cw.c.take_people_ask() {
                if cw.people.is_none() && cw.attach.is_none() {
                    match (&embeds, cw.win.embed_token()) {
                        (Some(e), Some(token)) => {
                            let asked = e.borrow_mut().request("contact-picker", token, atrium_mail::compose::PEOPLE_SLOT);
                            match asked.and_then(|id| e.borrow_mut().send(id, atrium_mail::compose::people_ask(field).encode()).map(|_| id)) {
                                Ok(id) => {
                                    cw.people = Some((id, field));
                                    cw.c.set_picking_people(true);
                                }
                                Err(err) => cw.c.ui.set(atrium_mail::compose::ComposeUi { error: Some(format!("Contacts didn't open: {err:?}")), ..cw.c.ui.get_cloned() }),
                            }
                        }
                        _ => cw.c.ui.set(atrium_mail::compose::ComposeUi { error: Some("Choosing people needs Contacts, which isn't reachable".into()), ..cw.c.ui.get_cloned() }),
                    }
                }
            }
            // The original under a reply, in a jailed doc-viewer.
            if let Some(embeds) = &embeds {
                let original = cw.c.original.borrow().clone();
                match (&original, cw.quote) {
                    (Some(doc), None) if !cw.quote_failed => {
                        if let Some(token) = cw.win.embed_token() {
                            match show(embeds, token, atrium_mail::compose::QUOTE_SLOT, doc, &[], mail.is_dark()) {
                                Ok(e) => cw.quote = Some(e),
                                Err(e) => {
                                    eprintln!("atrium-mail: the quoted message: {e}");
                                    cw.quote_failed = true;
                                }
                            }
                        }
                    }
                    (None, Some(e)) => {
                        let _ = embeds.borrow_mut().detach_embed(e);
                        cw.quote = None;
                    }
                    _ => {}
                }
                if cw.c.done().is_some() {
                    if let Some(e) = cw.quote.take() {
                        let _ = embeds.borrow_mut().detach_embed(e);
                    }
                    if let Some(e) = cw.attach.take() {
                        let _ = embeds.borrow_mut().detach_embed(e);
                    }
                    if let Some((e, _)) = cw.people.take() {
                        let _ = embeds.borrow_mut().detach_embed(e);
                    }
                    for f in cw.fields.iter_mut() {
                        if let Some(e) = f.take() {
                            let _ = embeds.borrow_mut().detach_embed(e);
                        }
                    }
                }
            }
            match cw.c.done() {
                None => true,
                Some(Done::Sent { send, label }) => {
                    mail.sent(send, label);
                    let _ = syncer.wake.send(atrium_mail::accounts::Wake::Now);
                    false
                }
                Some(Done::Discarded | Done::Kept) => false,
            }
        });
        // The settings window.
        if mail.take_settings_ask() {
            match &settings {
                Some(_) => {}
                None => match settings_window(&engine, embeds.as_ref()) {
                    Ok(w) => {
                        *w.s.persona.borrow_mut() = mail.persona.borrow().clone();
                        w.s.persona_known.set(persona_known.is_some());
                        settings = Some(w)
                    }
                    Err(e) => eprintln!("atrium-mail: the settings window: {e}"),
                },
            }
        }
        if mail.take_get_mail() {
            let _ = syncer.wake.send(atrium_mail::accounts::Wake::Now);
        }
        let mut close_settings = false;
        if let Some(sw) = settings.as_mut() {
            match sw.win.step(&mut sw.app, Some(Duration::ZERO)) {
                Ok(StepResult::Closed) => close_settings = true,
                Ok(_) => {}
                Err(e) => {
                    eprintln!("atrium-mail: the settings window: {e}");
                    close_settings = true;
                }
            }
            sw.size.set((sw.win.width, sw.win.height));
            sw.s.tick();
            if sw.s.take_added() {
                let _ = syncer.wake.send(atrium_mail::accounts::Wake::Now);
                mail.refresh();
            }
            close_settings |= sw.s.closed();
            if let Some(ticket) = sw.s.take_microsoft_ticket() {
                if let (false, None, Some(e), Some(token)) = (close_settings || sw.smime.is_some(), sw.microsoft, &embeds, sw.win.embed_token()) {
                    let mut e = e.borrow_mut();
                    match e.request("mail-sign-in", token, atrium_mail::settings::SYSTEM_SHEET_SLOT) {
                        Ok(id) if e.send(id, ticket.to_vec()).is_ok() => {
                            sw.microsoft = Some((id, ticket));
                            sw.s.microsoft_sheet_open.set(true);
                            sw.s.sign_in_note("Continue in the Microsoft sign-in sheet.");
                        }
                        Ok(id) => { let _ = e.detach_embed(id); sw.s.dismiss_microsoft(ticket, "Navigator could not open the sign-in session."); }
                        Err(_) => sw.s.dismiss_microsoft(ticket, "Navigator's sign-in sheet is unavailable."),
                    }
                } else if sw.microsoft.is_none() {
                    sw.s.dismiss_microsoft(ticket, "The sign-in sheet is unavailable.");
                }
            }
            if close_settings || sw.s.cancelled_sheet() {
                if let (Some(e), Some((id, ticket))) = (&embeds, sw.microsoft.take()) {
                    sw.s.dismiss_microsoft(ticket, "Microsoft sign-in cancelled.");
                    let _ = e.borrow_mut().detach_embed(id);
                }
            }
            #[cfg(feature = "legacy-smime-integration")]
            if let Some(account) = sw.s.take_preview_revocation() {
                if legacy_preview.as_ref().is_some_and(|p| p.account == account) {
                    if let (Some(e), Some((id, _))) = (&embeds, sw.smime.take()) {
                        let _ = e.borrow_mut().detach_embed(id);
                    }
                    sw.s.smime_note(None);
                }
            }
            let ask = sw.s.take_smime_ask();
            #[cfg(feature = "legacy-smime-integration")]
            let ask = ask.filter(|ask| {
                if *ask == atrium_mail::settings::SmimeAsk::LegacyBind {
                    if legacy_preview.is_none() && atrium_mail::settings::synthetic_legacy_sheet() {
                        match legacy_preview::PreviewFixture::seed(&engine.store) {
                            Ok(preview) => legacy_preview = Some(preview),
                            Err(e) => sw.s.sign_in_note(&format!("Could not create the synthetic account: {e}")),
                        }
                    }
                    if let Some(preview) = &legacy_preview { sw.s.bind_fixture(preview.account); }
                    return false;
                }
                true
            });
            if let Some(ask) = ask.filter(|_| !close_settings && sw.smime.is_none() && sw.microsoft.is_none()) {
                let request = embeds.as_ref().zip(sw.win.embed_token()).and_then(|(e, token)| {
                    use atrium_mail::settings::SmimeAsk;
                    let role = if ask != SmimeAsk::Provision {
                        "smime-legacy-read"
                    } else {
                        "smime-provision"
                    };
                    let mut e = e.borrow_mut();
                    #[cfg(feature = "legacy-smime-integration")]
                    if let Some(preview) = &legacy_preview {
                        use mail_smime::legacy_wire::Lifecycle;
                        let snapshot = match ask {
                            SmimeAsk::LegacyEnroll => Lifecycle::Enroll.encode().to_vec(),
                            SmimeAsk::LegacyForget => Lifecycle::Forget.encode().to_vec(),
                            _ => preview.snapshot(ask == SmimeAsk::LegacyUnsupported)?,
                        };
                        let id = e.request(role, token, atrium_mail::settings::SYSTEM_SHEET_SLOT).ok()?;
                        if e.send(id, snapshot).is_err() {
                            let _ = e.detach_embed(id);
                            return None;
                        }
                        return Some(id);
                    }
                    e.request(role, token, atrium_mail::settings::SYSTEM_SHEET_SLOT).ok()
                });
                sw.smime = request.map(|id| (id, Some(Instant::now() + Duration::from_secs(12))));
                sw.s.smime_note(request.is_none().then_some("Arca’s S/MIME sheet is unavailable."));
            }
            let smime_timed_out = sw.smime.is_some_and(|(_, deadline)| deadline.is_some_and(|d| Instant::now() >= d));
            if close_settings || smime_timed_out {
                if let (Some(e), Some((id, _))) = (&embeds, sw.smime.take()) {
                    let _ = e.borrow_mut().detach_embed(id);
                    sw.s.smime_note(Some("Arca’s S/MIME sheet could not open."));
                }
            }
            // Arca's password field, while an account is being added.
            if let Some(e) = &embeds {
                match (sw.s.wants_field() && !close_settings, sw.cred) {
                    (true, None) if Instant::now() >= sw.next_ask => {
                        sw.next_ask = Instant::now() + Duration::from_secs(2);
                        if let Some(token) = sw.win.embed_token() {
                            let asked = e.borrow_mut().request("credential", token, sw.s.cred.slot_key());
                            match asked {
                                Ok(id) => {
                                    let _ = e.borrow_mut().send(id, sw.s.cred.configure().encode());
                                    sw.cred = Some(id);
                                }
                                Err(err) => eprintln!("atrium-mail: Arca's password field: {err:?}"),
                            }
                        }
                    }
                    (false, Some(id)) => {
                        let _ = e.borrow_mut().detach_embed(id);
                        sw.cred = None;
                    }
                    _ => {}
                }
            }
        }
        if close_settings {
            settings = None;
        }
        if opened || save || composes.len() != before {
            remember_open(&store_dir, &composes);
        }
        thumbnails.step(&mail, win.embed_token());
        // Pictures asked for go to the fetch thread; what came back is kept
        // and, when its message is in the viewer, handed to it.
        for msg in mail.take_loads() {
            let want = engine.pictures_to_load(msg).unwrap_or_default();
            if loads.jobs.send((msg, want)).is_err() {
                mail.pictures_loaded(msg, Vec::new());
            }
        }
        while let Ok((msg, got)) = loads.done.try_recv() {
            let ids: Vec<String> = got.iter().map(|g| g.0.clone()).collect();
            mail.pictures_loaded(msg, got);
            if let (Some(embeds), Some(f)) = (&embeds, frame.as_ref()) {
                let same = mail.framed().is_some_and(|(m, d, _)| m == msg && d == f.doc);
                if f.msg == msg && same {
                    let kept: Vec<_> = engine.pictures(msg).unwrap_or_default().into_iter().filter(|(id, _)| ids.contains(id)).collect();
                    if let Err(e) = provide(embeds, f.embed, &kept) {
                        eprintln!("atrium-mail: doc-viewer: {e}");
                    }
                }
            }
        }
        while let Ok((name, apps)) = apps_done.try_recv() {
            mail.open_with_apps(&name, apps);
        }
        if let Ok((retry, note)) = copy_results.try_recv() {
            converting = false;
            retry_copy = retry;
            mail.file_note(note);
        }
        while let Ok(note) = file_done.try_recv() {
            mail.file_note(note);
        }
        if let Some(words) = mail.take_server_search() {
            let _ = syncer.wake.send(atrium_mail::accounts::Wake::Search(words));
        }
        for (msg, url) in mail.take_unsubscribes() {
            let tx = unsub_tx.clone();
            std::thread::spawn(move || {
                let r = match nuntius::launch::open() {
                    Ok(f) => {
                        let (mut c, _guard) = f.into_parts();
                        mail_engine::senders::post(&mut c, &url)
                    }
                    Err(e) => Err(format!("no fetcher ({e})")),
                };
                let _ = tx.send((msg, r));
            });
        }
        while let Ok((msg, r)) = unsub_done.try_recv() {
            mail.unsubscribed(msg, r);
        }
        for ask in mail.take_file_asks() {
            match ask.act {
                // The viewer follows `looking()` below.
                FileAct::Look => {}
                FileAct::Sanitize { activation } => {
                    if converting { mail.file_note("Preparing a PDF copy…".into()); continue; }
                    let token = win.embed_token();
                    let key = (ask.msg, ask.file.which.clone());
                    let ready = retry_copy.take().filter(|(k, _)| k == &key).map(|(_, fd)| fd);
                    use mail_engine::attachments::CopyKind;
                    let Some(kind) = CopyKind::from_mime(ask.file.mime) else { continue };
                    let visual = kind != CopyKind::Html;
                    let doc = if ready.is_none() {
                        match engine.prepare_attachment_document(ask.msg, ask.file.which.clone(), kind) {
                            Ok(doc) => Some(doc),
                            Err(e) => { mail.file_note(format!("Could not convert attachment: {e}")); continue; }
                        }
                    } else { None };
                    let stem = std::path::Path::new(&ask.file.name).file_stem().and_then(|s| s.to_str()).unwrap_or("attachment");
                    let name = format!("{stem}-sanitized.pdf");
                    converting = true;
                    mail.file_note(match kind {
                        CopyKind::Pptx | CopyKind::Odp => "Preparing slide images without speaker notes…".into(),
                        CopyKind::Xlsx | CopyKind::Ods => "Preparing sheet images using saved formula values…".into(),
                        CopyKind::Html => format!("Preparing {name}…"),
                        _ => format!("Preparing {name} as page images. Search and text selection are lost."),
                    });
                    let tx = copy_tx.clone();
                    std::thread::spawn(move || {
                        let pdf = match (ready, doc) {
                            (Some(fd), _) => Ok(fd),
                            (_, Some(prepare)) => prepare().map_err(|e| e.to_string()).and_then(|doc| sanitized::render(doc, token)),
                            _ => Err("Missing document".into()),
                        };
                        let result = match pdf {
                            Ok(fd) => match atrium_mail::files::open_in_app(&name, activation, &fd, None) {
                                Ok(app) if visual => (None, format!("Opened {name} in {app}. Page images have no search or text selection.")),
                                Ok(app) => (None, format!("Opened {name} in {app}")),
                                Err(e) => (Some((key, fd)), format!("{name}: {e}. Press Open sanitized copy to retry.")),
                            },
                            Err(e) => (None, format!("Could not create {name}: {e}")),
                        };
                        let _ = tx.send(result);
                    });
                }
                FileAct::Apps => {
                    let (tx, name, mime) = (apps_tx.clone(), ask.file.name.clone(), ask.file.mime.unwrap_or_default());
                    std::thread::spawn(move || {
                        let _ = tx.send((name, atrium_mail::files::apps_for(mime)));
                    });
                }
                FileAct::Open { activation, app } => match engine.attachment(ask.msg, &ask.file.which).map_err(|e| e.to_string()).and_then(|a| atrium_mail::files::sealed(&a.bytes).map_err(|e| e.to_string())) {
                    // The hand-over may start an app: off the window's thread.
                    Ok(fd) => {
                        mail.file_note(format!("Opening {}…", ask.file.name));
                        let (tx, name) = (file_done_tx.clone(), ask.file.name.clone());
                        std::thread::spawn(move || {
                            let r = atrium_mail::files::open_in_app(&name, activation, &fd, app.as_deref());
                            let _ = tx.send(match r {
                                Ok(app) => format!("Opened {name} in {app}"),
                                Err(why) => format!("Couldn't open {name}: {why}"),
                            });
                        });
                    }
                    Err(e) => mail.file_note(format!("Couldn't open {}: {e}", ask.file.name)),
                },
                FileAct::Save if saving.is_some() || exporting.is_some() => mail.file_note("Already saving a file".into()),
                FileAct::Save => match (&embeds, win.embed_token()) {
                    (Some(e), Some(token)) => {
                        let origin = engine.origin(ask.msg).unwrap_or_else(|_| "mail".into());
                        let filter = limen::picker::Filter::save(&ask.file.name, &origin);
                        let asked = e.borrow_mut().request("picker", token, atrium_mail::view::PICK_SLOT);
                        match asked.and_then(|id| e.borrow_mut().send(id, limen::picker::ToChild::Open(filter).encode()).map(|_| id)) {
                            Ok(id) => {
                                saving = Some((id, ask.msg, ask.file.clone()));
                                mail.set_saving(true);
                            }
                            Err(err) => mail.file_note(format!("The picker didn't open: {err:?}")),
                        }
                    }
                    _ => mail.file_note("Saving needs the system picker, which isn't running".into()),
                },
            }
        }
        if let Some((folder, name)) = mail.take_import() {
            match (&embeds, win.embed_token()) {
                _ if print_ask.is_some() || printing.is_some() || saving.is_some() || exporting.is_some() || importing.is_some() => mail.file_note("Already printing or saving".into()),
                (Some(e), Some(token)) => {
                    let filter = limen::picker::Filter { title: format!("Import mail into {name}"), ..limen::picker::Filter::file() };
                    let asked = e.borrow_mut().request("picker", token, atrium_mail::view::PICK_SLOT);
                    match asked.and_then(|id| e.borrow_mut().send(id, limen::picker::ToChild::Open(filter).encode()).map(|_| id)) {
                        Ok(id) => {
                            importing = Some((id, folder, name));
                            mail.set_saving(true);
                        }
                        Err(err) => mail.file_note(format!("The picker didn't open: {err:?}")),
                    }
                }
                _ => mail.file_note("Importing needs the system picker, which isn't running".into()),
            }
        }
        while let Ok((note, done)) = imported.try_recv() {
            mail.file_note(note);
            if done {
                let _ = syncer.wake.send(atrium_mail::accounts::Wake::Now);
            }
        }
        if let Some(ask) = mail.take_export() {
            match (&embeds, win.embed_token()) {
                _ if print_ask.is_some() || printing.is_some() || saving.is_some() || exporting.is_some() || importing.is_some() => mail.file_note("Already printing or saving".into()),
                (Some(e), Some(token)) => {
                    let filter = limen::picker::Filter::save(&ask.name, "mail");
                    let asked = e.borrow_mut().request("picker", token, atrium_mail::view::PICK_SLOT);
                    match asked.and_then(|id| e.borrow_mut().send(id, limen::picker::ToChild::Open(filter).encode()).map(|_| id)) {
                        Ok(id) => {
                            exporting = Some((id, ask));
                            mail.set_saving(true);
                        }
                        Err(err) => mail.file_note(format!("The picker didn't open: {err:?}")),
                    }
                }
                _ => mail.file_note("Exporting needs the system picker, which isn't running".into()),
            }
        }
        if let Some(ask) = mail.take_print() {
            if print_ask.is_some() || saving.is_some() || exporting.is_some() {
                mail.file_note("Already printing or saving".into());
            } else if embeds.is_none() || win.embed_token().is_none() {
                mail.file_note("Printing needs Limen, which isn't running".into());
            } else {
                print_pdf = Some((message_pdf(&ask, pergola::print::Paper::A4), false));
                print_ask = Some(ask);
            }
        }
        if let Some((rx, again)) = &print_pdf {
            let again = *again;
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {}
                r => {
                    print_pdf = None;
                    let r = r.map_err(|_| "the layout stopped".to_string()).and_then(|r| r);
                    let r = match (r, &embeds, win.embed_token(), again) {
                        (Ok(pdf), Some(e), _, true) => printing.as_mut().map(|p| p.document_bytes(e, &pdf).map_err(|e| format!("{e:?}"))).unwrap_or(Ok(())),
                        (Ok(pdf), Some(e), Some(token), false) => {
                            let title = print_ask.as_ref().map(|a| a.subject.clone()).unwrap_or_default();
                            pergola::print::Printing::start_bytes(e, token, atrium_mail::view::PICK_SLOT, &pdf, &title, true, None).map(|p| {
                                printing = Some(p);
                                mail.set_saving(true);
                            }).map_err(|e| format!("the print sheet didn't open ({e:?})"))
                        }
                        (Ok(_), ..) => Err("Limen isn't running".into()),
                        (Err(e), ..) => Err(e),
                    };
                    if let Err(why) = r {
                        mail.file_note(format!("Couldn't print: {why}"));
                        if let (Some(p), Some(e)) = (printing.take(), &embeds) {
                            p.cancel(e);
                        }
                        print_ask = None;
                        mail.set_saving(false);
                    }
                }
            }
        }
        if let Some(embeds) = &embeds {
            let want = mail.looking();
            if want.as_ref().map(|(m, f)| (*m, &f.which)) != looked.as_ref().map(|(m, w, _)| (*m, w)) {
                if let Some((_, _, e)) = looked.take() {
                    let _ = embeds.borrow_mut().detach_embed(e);
                }
                if let (Some((msg, f)), Some(token)) = (want.as_ref(), win.embed_token()) {
                    match look(embeds, &engine, token, *msg, f, mail.is_dark()) {
                        Ok(e) => looked = Some((*msg, f.which.clone(), e)),
                        Err(why) => {
                            eprintln!("atrium-mail: quick look: {why}");
                            mail.look_failed(&why);
                        }
                    }
                }
            }
        } else if mail.looking().is_some() {
            mail.look_failed("Quick look needs Limen, which isn't running");
        }
        if let Some(embeds) = &embeds {
            let want = mail.framed();
            // A new viewer for another message, or for a document converted again.
            if want.as_ref().map(|w| (w.0, &w.1)) != frame.as_ref().map(|f| (f.msg, &f.doc)) {
                if let Some(f) = frame.take() {
                    let _ = embeds.borrow_mut().detach_embed(f.embed);
                }
                if let (Some((msg, doc, dark)), Some(token)) = (want.as_ref(), win.embed_token()) {
                    if failed != Some(*msg) {
                        let remote = engine.pictures(*msg).unwrap_or_default();
                        match show(embeds, token, atrium_mail::view::FRAME_SLOT, &doc.0, &remote, *dark) {
                            Ok(embed) => frame = Some(Frame { msg: *msg, doc: doc.clone(), embed, dark: *dark }),
                            Err(e) => {
                                eprintln!("atrium-mail: doc-viewer: {e}");
                                failed = Some(*msg);
                            }
                        }
                    }
                }
            } else if let (Some(f), Some((_, _, dark))) = (frame.as_mut(), want.as_ref()) {
                if f.dark != *dark {
                    f.dark = *dark;
                    let _ = embeds.borrow_mut().send(f.embed, limen::doc_viewer::ToChild::SetTheme { dark: *dark }.encode());
                }
            }
            loop {
                let ev = embeds.borrow_mut().poll(Duration::from_millis(0));
                let step = match (&mut printing, &ev) {
                    (Some(p), Ok(Some(pev))) => p.handle(embeds, pev),
                    _ => None,
                };
                if let Some(step) = step {
                    use pergola::print::{Orientation, Outcome, Paper, Step};
                    match step {
                        Step::Relayout { paper, orientation, .. } => {
                            if let Some(ask) = &print_ask {
                                let p = match orientation {
                                    Orientation::Portrait => paper,
                                    Orientation::Landscape => Paper { w_pt: paper.h_pt, h_pt: paper.w_pt },
                                };
                                print_pdf = Some((message_pdf(ask, p), true));
                            }
                        }
                        Step::Done(o) => {
                            printing = None;
                            print_ask = None;
                            print_pdf = None;
                            mail.set_saving(false);
                            match o {
                                Outcome::Queued => mail.file_note("Sent to the printer".into()),
                                Outcome::Saved(name) => mail.file_note(format!("Saved {name}")),
                                Outcome::Cancelled => {}
                                Outcome::Failed(why) => mail.file_note(format!("Couldn't print: {why}")),
                            }
                        }
                        Step::Pending => {}
                    }
                    continue;
                }
                match ev {
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if frame.as_ref().is_some_and(|f| f.embed == embed) => {
                        match limen::doc_viewer::ToParent::decode(&bytes) {
                            Some(limen::doc_viewer::ToParent::LinkActivated { url }) => mail.link(&url),
                            Some(limen::doc_viewer::ToParent::Error { code }) => eprintln!("atrium-mail: doc-viewer error {code}"),
                            _ => {}
                        }
                    }
                    // Files picked for a compose window: read them in.
                    Ok(Some(limen::proto::ParentEvent::MessageFd { embed, bytes })) if composes.iter().any(|c| c.attach == Some(embed)) => {
                        let fd = embeds.borrow_mut().take_fd();
                        let cw = composes.iter().find(|c| c.attach == Some(embed)).unwrap();
                        if let (Some(limen::picker::ToParent::File { name, .. }), Some(fd)) = (limen::picker::ToParent::decode(&bytes), fd) {
                            use std::io::Read;
                            let mut buf = Vec::new();
                            let max = atrium_mail::compose::ATTACH_MAX as u64;
                            match File::from(fd).take(max + 1).read_to_end(&mut buf) {
                                Ok(n) if n as u64 > max => cw.c.ui.set(atrium_mail::compose::ComposeUi { error: Some(format!("“{name}” is too large to attach")), ..cw.c.ui.get_cloned() }),
                                Ok(_) => cw.c.attach(&name, buf),
                                Err(e) => cw.c.ui.set(atrium_mail::compose::ComposeUi { error: Some(format!("Couldn't read “{name}”: {e}")), ..cw.c.ui.get_cloned() }),
                            }
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if composes.iter().any(|c| c.attach == Some(embed)) => {
                        let end = matches!(limen::picker::ToParent::decode(&bytes), Some(limen::picker::ToParent::Done { .. } | limen::picker::ToParent::Cancelled | limen::picker::ToParent::Failed { .. }));
                        if end {
                            let _ = embeds.borrow_mut().detach_embed(embed);
                            if let Some(cw) = composes.iter_mut().find(|c| c.attach == Some(embed)) {
                                cw.attach = None;
                                cw.c.set_attaching(false);
                            }
                        }
                    }
                    // A field typed in Contacts is on screen: Mail's people, once.
                    Ok(Some(limen::proto::ParentEvent::Attached { embed })) if composes.iter().any(|c| c.fields.contains(&Some(embed))) => {
                        let people = engine.store.people(now()).unwrap_or_default();
                        let _ = embeds.borrow_mut().send(embed, atrium_mail::compose::mail_candidates(&people).encode());
                    }
                    // Tab out of a field typed in Contacts: on to the widget
                    // after it (Subject), or back.
                    Ok(Some(limen::proto::ParentEvent::FocusOut { embed, forward })) if composes.iter().any(|c| c.fields.contains(&Some(embed))) => {
                        if let Some(cw) = composes.iter_mut().find(|c| c.fields.contains(&Some(embed))) {
                            let n = cw.fields.iter().position(|f| *f == Some(embed)).unwrap_or(0);
                            if let Some(r) = cw.app.slot_rect(atrium_mail::compose::field_slot(n)) {
                                cw.app.focus_from(r, !forward);
                            }
                        }
                    }
                    // A recipient chosen in a field typed in Contacts.
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if composes.iter().any(|c| c.fields.contains(&Some(embed))) => {
                        if let Some(cw) = composes.iter().find(|c| c.fields.contains(&Some(embed))) {
                            let n = cw.fields.iter().position(|f| *f == Some(embed)).unwrap_or(0);
                            if let Some(limen::contacts::ToParent::Chosen { name, value }) = limen::contacts::ToParent::decode(&bytes) {
                                if mail_compose::write::address(&value).is_ok() {
                                    cw.c.add_people(n, &[(name, value)]);
                                    eprintln!("atrium-mail: Contacts' field chose a recipient for {}: {} now", FIELD_NAMES[n], cw.c.recipient_count(n));
                                }
                            }
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed } | limen::proto::ParentEvent::Detached { embed })) if composes.iter().any(|c| c.fields.contains(&Some(embed))) => {
                        if let Some(cw) = composes.iter_mut().find(|c| c.fields.contains(&Some(embed))) {
                            if let Some(n) = cw.fields.iter().position(|f| *f == Some(embed)) {
                                cw.fields[n] = None;
                                cw.c.set_in_contacts(n, false);
                                cw.fields_refused = true;
                            }
                        }
                    }
                    // Contacts' picker answers once: the people, or Cancelled.
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if composes.iter().any(|c| c.people.is_some_and(|p| p.0 == embed)) => {
                        let _ = embeds.borrow_mut().detach_embed(embed);
                        if let Some(cw) = composes.iter_mut().find(|c| c.people.is_some_and(|p| p.0 == embed)) {
                            if let Some((_, field)) = cw.people.take() {
                                let picked = atrium_mail::compose::people_picked(&bytes);
                                cw.c.add_people(field, &picked);
                                eprintln!("atrium-mail: Contacts' picker gave {} for {}: {} now", picked.len(), FIELD_NAMES[field.min(2)], cw.c.recipient_count(field));
                            }
                            cw.c.set_picking_people(false);
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed } | limen::proto::ParentEvent::Detached { embed })) if composes.iter().any(|c| c.people.is_some_and(|p| p.0 == embed)) => {
                        if let Some(cw) = composes.iter_mut().find(|c| c.people.is_some_and(|p| p.0 == embed)) {
                            cw.people = None;
                            cw.c.set_picking_people(false);
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if composes.iter().any(|c| c.attach == Some(embed)) => {
                        if let Some(cw) = composes.iter_mut().find(|c| c.attach == Some(embed)) {
                            cw.attach = None;
                            cw.c.set_attaching(false);
                        }
                    }
                    // The file picked for an import: read it on a thread,
                    // each message checked in a parse jail and queued to go up.
                    Ok(Some(limen::proto::ParentEvent::MessageFd { embed, bytes })) if importing.as_ref().is_some_and(|s| s.0 == embed) => {
                        let fd = embeds.borrow_mut().take_fd();
                        let (_, folder, fname) = importing.clone().unwrap();
                        match (limen::picker::ToParent::decode(&bytes), fd) {
                            (Some(limen::picker::ToParent::File { name, .. }), Some(fd)) => {
                                let (store, parser) = (engine.store.clone(), engine.parser.clone());
                                let tx = imported_tx.clone();
                                mail.file_note(format!("Reading {name}…"));
                                std::thread::spawn(move || {
                                    // A big file says how far it has got.
                                    let r = store.folder(folder).map_err(|e| e.to_string()).and_then(|f| {
                                        let ptx = tx.clone();
                                        let mut progress = |p: &mail_engine::import::Imported| {
                                            let _ = ptx.send((p.progress_line(&name), false));
                                        };
                                        mail_engine::import::import_with(&store, &parser, f.account, folder, std::io::BufReader::new(File::from(fd)), &mut progress).map_err(|e| e.to_string())
                                    });
                                    let _ = tx.send(match r {
                                        Ok(x) => (x.line(&fname), true),
                                        Err(why) => (format!("Couldn't import {name}: {why}"), true),
                                    });
                                });
                            }
                            _ => eprintln!("atrium-mail: an odd message with a descriptor from the picker"),
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if importing.as_ref().is_some_and(|s| s.0 == embed) => {
                        let end = match limen::picker::ToParent::decode(&bytes) {
                            Some(limen::picker::ToParent::Done { .. } | limen::picker::ToParent::Cancelled) => true,
                            Some(limen::picker::ToParent::Failed { why }) => {
                                mail.file_note(format!("The picker couldn't open it: {why}"));
                                true
                            }
                            _ => false,
                        };
                        if end {
                            let _ = embeds.borrow_mut().detach_embed(embed);
                            importing = None;
                            mail.set_saving(false);
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if importing.as_ref().is_some_and(|s| s.0 == embed) => {
                        importing = None;
                        mail.set_saving(false);
                    }
                    // The picker made the export's file: write the mbox on a
                    // thread (all mail can be large), and say when it's done.
                    Ok(Some(limen::proto::ParentEvent::MessageFd { embed, bytes })) if exporting.as_ref().is_some_and(|s| s.0 == embed) => {
                        let fd = embeds.borrow_mut().take_fd();
                        let what = exporting.as_ref().unwrap().1.what.clone();
                        match (limen::picker::ToParent::decode(&bytes), fd) {
                            (Some(limen::picker::ToParent::File { name, write: true, .. }), Some(fd)) => {
                                let store = engine.store.clone();
                                let tx = file_done_tx.clone();
                                mail.file_note(format!("Exporting to {name}…"));
                                std::thread::spawn(move || {
                                    let file = File::from(fd);
                                    let r = mail_engine::export::messages(&store, &what).map_err(|e| e.to_string()).and_then(|ids| {
                                        let mut out = std::io::BufWriter::new(&file);
                                        mail_engine::export::mbox(&store, &ids, &mut out).map_err(|e| e.to_string())
                                    });
                                    let r = r.and_then(|x| file.sync_all().map(|_| x).map_err(|e| e.to_string()));
                                    let _ = tx.send(match r {
                                        Ok(x) => x.line(&name),
                                        Err(why) => format!("Couldn't export to {name}: {why}"),
                                    });
                                });
                            }
                            _ => eprintln!("atrium-mail: an odd message with a descriptor from the picker"),
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if exporting.as_ref().is_some_and(|s| s.0 == embed) => {
                        let end = match limen::picker::ToParent::decode(&bytes) {
                            Some(limen::picker::ToParent::Done { .. } | limen::picker::ToParent::Cancelled) => true,
                            Some(limen::picker::ToParent::Failed { why }) => {
                                mail.file_note(format!("The picker couldn't save it: {why}"));
                                true
                            }
                            _ => false,
                        };
                        if end {
                            let _ = embeds.borrow_mut().detach_embed(embed);
                            exporting = None;
                            mail.set_saving(false);
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if exporting.as_ref().is_some_and(|s| s.0 == embed) => {
                        exporting = None;
                        mail.set_saving(false);
                    }
                    // The picker made the new file: write the attachment into it.
                    Ok(Some(limen::proto::ParentEvent::MessageFd { embed, bytes })) if saving.as_ref().is_some_and(|s| s.0 == embed) => {
                        let fd = embeds.borrow_mut().take_fd();
                        let (_, msg, f) = saving.as_ref().unwrap();
                        match (limen::picker::ToParent::decode(&bytes), fd) {
                            (Some(limen::picker::ToParent::File { name, write: true, .. }), Some(fd)) => {
                                let r = engine.attachment(*msg, &f.which).map_err(|e| e.to_string()).and_then(|a| {
                                    let mut out = File::from(fd);
                                    out.write_all(&a.bytes).and_then(|_| out.sync_all()).map_err(|e| e.to_string())
                                });
                                mail.file_note(match r {
                                    Ok(()) => format!("Saved {name}"),
                                    Err(why) => format!("Couldn't save {name}: {why}"),
                                });
                            }
                            _ => eprintln!("atrium-mail: an odd message with a descriptor from the picker"),
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if saving.as_ref().is_some_and(|s| s.0 == embed) => {
                        let end = match limen::picker::ToParent::decode(&bytes) {
                            Some(limen::picker::ToParent::Done { .. } | limen::picker::ToParent::Cancelled) => true,
                            Some(limen::picker::ToParent::Failed { why }) => {
                                mail.file_note(format!("The picker couldn't save it: {why}"));
                                true
                            }
                            _ => false,
                        };
                        if end {
                            let _ = embeds.borrow_mut().detach_embed(embed);
                            saving = None;
                            mail.set_saving(false);
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if saving.as_ref().is_some_and(|s| s.0 == embed) => {
                        saving = None;
                        mail.set_saving(false);
                    }
                    // Ctrl+P in a PDF's quick look: print the attachment as it is.
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if looked.as_ref().is_some_and(|l| l.2 == embed) => {
                        let asked = limen::pdf_viewer::ToParent::decode(&bytes) == Some(limen::pdf_viewer::ToParent::PrintAsked);
                        if let (true, None, None, Some((msg, f)), Some(token)) = (asked, &print_ask, &saving, mail.looking(), win.embed_token()) {
                            let r = engine.attachment(msg, &f.which).map_err(|e| e.to_string()).and_then(|a| {
                                let title = f.name.strip_suffix(".pdf").unwrap_or(&f.name).to_string();
                                pergola::print::Printing::start_bytes(embeds, token, atrium_mail::view::PICK_SLOT, &a.bytes, &title, false, None).map_err(|e| format!("the print sheet didn't open ({e:?})"))
                            });
                            match r {
                                Ok(p) => {
                                    printing = Some(p);
                                    print_ask = Some(atrium_mail::view::PrintAsk { msg, subject: f.name.clone(), head: String::new(), text: String::new(), attachments: Vec::new() });
                                    mail.set_saving(true);
                                }
                                Err(why) => mail.file_note(format!("Couldn't print {}: {why}", f.name)),
                            }
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if looked.as_ref().is_some_and(|l| l.2 == embed) => {
                        looked = None;
                        mail.look_failed("The viewer went away");
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed } | limen::proto::ParentEvent::Detached { embed }))
                        if settings.as_ref().is_some_and(|s| s.microsoft.is_some_and(|(id, _)| id == embed)) => {
                        if let Some(sw) = settings.as_mut() {
                            let (_, ticket) = sw.microsoft.take().unwrap();
                            sw.s.dismiss_microsoft(ticket, "The Microsoft sign-in sheet closed.");
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if (bytes == b"failed" || bytes == b"complete" || bytes == b"cancelled") && settings.as_ref().is_some_and(|s| s.microsoft.is_some_and(|(id, _)| id == embed)) => {
                        if let Some(sw) = settings.as_mut() {
                            let (_, ticket) = sw.microsoft.take().unwrap();
                            sw.s.microsoft_sheet_open.set(false);
                            if bytes == b"complete" { sw.s.complete_microsoft(ticket); }
                            else if bytes == b"cancelled" { sw.s.dismiss_microsoft(ticket, "Microsoft sign-in cancelled."); }
                            else { sw.s.dismiss_microsoft(ticket, "Navigator could not complete Microsoft sign-in."); }
                            let _ = embeds.borrow_mut().detach_embed(embed);
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Attached { embed }))
                        if settings.as_ref().is_some_and(|sw| sw.smime.is_some_and(|(id, _)| id == embed)) => {
                        if let Some(sw) = settings.as_mut() {
                            sw.smime = Some((embed, None));
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes }))
                        if settings.as_ref().is_some_and(|sw| sw.smime.is_some_and(|(id, _)| id == embed)) => {
                        #[cfg(feature = "legacy-smime-integration")]
                        if let Some(preview) = &legacy_preview {
                            let outcome = match bytes.as_slice() {
                                b"opened" => Some(("OPENED", "Opened the synthetic legacy S/MIME message.")),
                                b"closed" => Some(("CLOSED", "Couldn’t open this legacy S/MIME message.")),
                                b"cancelled" => Some(("CANCELLED", "Legacy S/MIME action cancelled.")),
                                b"enrolled" => Some(("ENROLLED", "Enrolled the synthetic account’s legacy S/MIME key.")),
                                b"forgotten" => Some(("FORGOTTEN", "Forgot the synthetic account’s legacy S/MIME key.")),
                                _ => None,
                            };
                            if let (Some(sw), Some((marker, note))) = (settings.as_mut(), outcome) {
                                sw.smime = None;
                                let _ = embeds.borrow_mut().detach_embed(embed);
                                sw.s.smime_note(Some(note));
                                // Preview outcomes belong to Settings only.
                                // Do not select a message, refresh the reader,
                                // or write flags while resolving the sheet.
                                assert!(preview.still_unread().expect("check synthetic preview"));
                                println!("MAIL_SIGNED_LEGACY_{marker}_UNREAD_NO_WRITES");
                                println!("MAIL_SIGNED_LEGACY_{marker}");
                            }
                            continue;
                        }
                        use limen::smime_provision::Outcome;
                        if let (Some(sw), Some(outcome)) = (settings.as_mut(), Outcome::decode(&bytes)) {
                            sw.smime = None;
                            let _ = embeds.borrow_mut().detach_embed(embed);
                            match outcome {
                                Outcome::Provisioned { .. } => {
                                    sw.s.smime_note(Some("S/MIME identity added to this persona."));
                                    mail.refresh();
                                }
                                Outcome::Cancelled => sw.s.smime_note(None),
                                Outcome::Locked => sw.s.smime_note(Some("Unlock Arca, then try again.")),
                                Outcome::Failed => sw.s.smime_note(Some("Arca couldn’t add this identity. Choose a matching DER certificate and unencrypted RSA PKCS#8 key.")),
                            }
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed } | limen::proto::ParentEvent::Detached { embed }))
                        if settings.as_ref().is_some_and(|sw| sw.smime.is_some_and(|(id, _)| id == embed)) => {
                        if let Some(sw) = settings.as_mut() {
                            sw.smime = None;
                            sw.s.smime_note(Some("Arca’s S/MIME sheet closed."));
                        }
                    }
                    // Arca's field in the settings window: filled, or its handle.
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if settings.as_ref().is_some_and(|s| s.cred == Some(embed)) => {
                        if let (Some(m), Some(sw)) = (limen::credential::ToParent::decode(&bytes), settings.as_ref()) {
                            sw.s.cred.apply(m);
                        }
                    }
                    // Arca's side went: what was typed went with it.
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if settings.as_ref().is_some_and(|s| s.cred == Some(embed)) => {
                        if let Some(sw) = settings.as_mut() {
                            sw.cred = None;
                            sw.s.cred_state.set(Default::default());
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed })) if frame.as_ref().is_some_and(|f| f.embed == embed) => {
                        eprintln!("atrium-mail: the doc-viewer went away");
                        failed = frame.take().map(|f| f.msg);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        if let Some(sw) = settings.as_mut() {
                            if sw.smime.take().is_some() {
                                sw.s.smime_note(Some("Lost the connection to Arca’s S/MIME sheet."));
                            }
                            if let Some((_, ticket)) = sw.microsoft.take() {
                                sw.s.dismiss_microsoft(ticket, "Lost the connection to the Microsoft sign-in sheet.");
                            }
                        }
                        eprintln!("atrium-mail: limend: {e:?}");
                        break;
                    }
                }
            }
        }
        // A plain store says so under the account list; a refused
        // persona says why once (§6.4a A2).
        if !at_rest.sealed() {
            let refused = *syncer.refused.lock().unwrap();
            if refused.is_some() && !refused_told {
                refused_told = true;
                mail.file_note(refused.unwrap_or_default().into());
            }
            mail.set_at_rest(Some((atrium_mail::at_rest::PLAIN_LINE, refused.is_some())));
        }
        // A server search's result first: it counts what it added.
        if let Some(r) = syncer.searched.lock().unwrap().take() {
            mail.server_searched(r);
        }
        // The index changes under the window as sync stores mail.
        let synced = syncer.changed.swap(false, std::sync::atomic::Ordering::AcqRel);
        if synced || refreshed.elapsed() > Duration::from_secs(5) {
            refreshed = Instant::now();
            mail.refresh();
            if let Some(sw) = &settings {
                sw.s.reload();
            }
            // What to tell Praeco, posted from its own thread (quiet hours
            // are the person's local time).
            let now = now_secs();
            for p in notifier.check_local(&engine, now, atrium_mail::settings::local_offset(now)) {
                let _ = notes.send(p);
            }
        }
        if trace {
            let ui = mail.ui.get_cloned();
            let t = format!(
                "places=[{}] folder={:?} count={} cursor={:?} reading={}",
                ui.places.iter().map(|p| format!("{}:{}", p.label, p.count)).collect::<Vec<_>>().join(","),
                ui.folder,
                ui.count,
                ui.cursor,
                ui.reading.as_ref().map(|r| format!("{:?} msgs={} open={}", r.subject, r.msgs.len(), r.msgs.iter().filter(|m| m.open).count())).unwrap_or("-".into()),
            );
            if t != last {
                eprintln!("atrium-mail: {t}");
                last = t;
            }
        }
    }
    let _ = syncer.wake.send(atrium_mail::accounts::Wake::Stop);
}

/// The signed guest gate runs this test under the live Work Mail launch UID,
/// after the trusted worker has enrolled its disposable JMAP account.
#[cfg(all(test, feature = "legacy-smime-integration"))]
#[test]
#[ignore = "requires the signed Work Mail jail and an enrolled fixture"]
fn signed_account_removal_recovers_in_settings() {
    use atrium_mail::settings::Settings;
    use mail_store::removal::Lifecycle;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store");
    let arca = atrium_mail::accounts::arca_socket();
    let settings = |store: &Store, path: PathBuf| {
        let engine = Rc::new(Engine::new(store.clone(), Parser { program: "/nonexistent".into() }));
        Settings::new(engine, Arc::new(AtomicBool::new(true)), path)
    };
    let until = |s: &Settings, ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            s.tick();
            if ready() { break; }
            assert!(Instant::now() < deadline, "{:?}", s.ui.get_cloned().note);
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let id = {
        let store = Store::open(&db).unwrap();
        let preview = legacy_preview::PreviewFixture::seed(&store).unwrap();
        let id = preview.account;
        let s = settings(&store, arca.clone());
        s.bind_fixture(id);
        until(&s, &|| matches!(store.account_lifecycle(id), Ok(Some(Lifecycle::Enrolled(_)))));
        assert!(preview.snapshot(false).is_some());
        let offline = settings(&store, dir.path().join("offline"));
        offline.remove(id);
        assert_eq!(offline.ui.get_cloned().removing, Some(id));
        offline.remove(id);
        until(&offline, &|| offline.ui.get_cloned().note.is_some_and(|n| n.contains("Retry in Accounts")));
        assert!(matches!(store.account_lifecycle(id), Ok(Some(Lifecycle::Removing(_)))));
        assert!(preview.snapshot(false).is_none());
        assert!(preview.still_unread().unwrap());
        id
    };
    let reopened = Store::open(&db).unwrap();
    let s = settings(&reopened, arca);
    until(&s, &|| reopened.accounts().unwrap().is_empty());
    assert_eq!(reopened.account_lifecycle(id).unwrap(), None);
    assert!(legacy_preview::PreviewFixture::reopen(&reopened).unwrap().is_none());
    assert!(reopened.accounts().unwrap().is_empty());
}
