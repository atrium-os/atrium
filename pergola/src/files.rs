//! Files (Scrinium), as an app asks it to show a file (scrinium.md §4.5).
//!
//! "Show in Files": the person's own Files window comes up on one of their
//! folders with the file selected. The app names the folder and the file's
//! own name, never a path, and learns nothing back but whether Files took
//! the ask: not the folder's contents, nor whether the file is still there.
//!
//! ```ignore
//! // In the button's handler: the press, which Files spends.
//! let press = pergola::clipboard::current_activation();
//! let ask = files::show(&embeds, token, SHOW_SLOT, Folder::Downloads, "report.pdf", press)?;
//! // then, for each event from embeds.poll():
//! if let Some(answer) = files::shown(&embeds, ask, &ev) { ... }
//! ```

use std::cell::RefCell;
use std::rc::Rc;

pub use limen::picker::Folder;

use crate::clipboard::Token;
use crate::embed::{EmbedId, Embeds, Error, ParentEvent, WindowToken};
use crate::slot::SlotKey;

/// Ask Files to show `name` in the person's `folder`, in this app's
/// persona, with `press`, the person's press on the app's button (Files
/// refuses without one). `slot` is never drawn: Files answers in a window
/// of its own.
pub fn show(embeds: &Rc<RefCell<Embeds>>, window: WindowToken, slot: SlotKey, folder: Folder, name: &str, press: Token) -> Result<EmbedId, Error> {
    let ask = limen::picker::ToChild::Show { folder, name: name.to_string(), press };
    if limen::picker::ToChild::decode(&ask.encode()).is_none() {
        return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "a file's own name, with no folder in it (limen::picker::plain_name)")));
    }
    let mut e = embeds.borrow_mut();
    let embed = e.request("picker", window, slot)?;
    if let Err(err) = e.send(embed, ask.encode()) {
        let _ = e.detach_embed(embed);
        return Err(err);
    }
    Ok(embed)
}

/// As [`show`], for `name` in the folder `at` (part by part) below the
/// person's `folder` (limen `ShowAt`).
pub fn show_at(embeds: &Rc<RefCell<Embeds>>, window: WindowToken, slot: SlotKey, folder: Folder, at: &[String], name: &str, press: Token) -> Result<EmbedId, Error> {
    if at.is_empty() {
        return show(embeds, window, slot, folder, name, press);
    }
    let ask = limen::picker::ToChild::ShowAt { folder, at: at.to_vec(), name: name.to_string(), press };
    send_ask(embeds, window, slot, ask)
}

/// Ask Files to ask the person, in a sheet of its own in `slot` (which
/// the app draws over its window while the ask is open), whether to
/// delete `name` in `at` below their `folder`. Files shows what it found,
/// never the app's words, and deletes only on the person's press there.
/// Answered by [`removed`].
pub fn remove(embeds: &Rc<RefCell<Embeds>>, window: WindowToken, slot: SlotKey, folder: Folder, at: &[String], name: &str) -> Result<EmbedId, Error> {
    let ask = limen::picker::ToChild::Remove { folder, at: at.to_vec(), name: name.to_string() };
    send_ask(embeds, window, slot, ask)
}

fn send_ask(embeds: &Rc<RefCell<Embeds>>, window: WindowToken, slot: SlotKey, ask: limen::picker::ToChild) -> Result<EmbedId, Error> {
    if limen::picker::ToChild::decode(&ask.encode()).is_none() {
        return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "plain names below one of the person's folders (limen::picker::below_folder)")));
    }
    // One borrow at a time: the request's ends before the send's.
    let embed = embeds.borrow_mut().request("picker", window, slot)?;
    let sent = embeds.borrow_mut().send(embed, ask.encode());
    if let Err(err) = sent {
        let _ = embeds.borrow_mut().detach_embed(embed);
        return Err(err);
    }
    Ok(embed)
}

/// Files' answer to a [`remove`] ask, if `ev` is it: `Ok(true)` deleted,
/// `Ok(false)` the person said no. The ask is detached by then.
pub fn removed(embeds: &Rc<RefCell<Embeds>>, embed: EmbedId, ev: &ParentEvent) -> Option<Result<bool, String>> {
    let answer = match ev {
        ParentEvent::Message { embed: e, bytes } if *e == embed => match limen::picker::ToParent::decode(bytes) {
            Some(limen::picker::ToParent::Done { files: 0 }) => Ok(true),
            Some(limen::picker::ToParent::Cancelled) => Ok(false),
            Some(limen::picker::ToParent::Failed { why }) => Err(why),
            _ => Err("an odd answer from Files".into()),
        },
        ParentEvent::ChildLost { embed: e } | ParentEvent::Detached { embed: e } | ParentEvent::Dropped { embed: e } if *e == embed =>
            Err("Files went away".into()),
        _ => return None,
    };
    let _ = embeds.borrow_mut().detach_embed(embed);
    Some(answer)
}

/// Files' answer to the ask `embed`, if `ev` is it: `Ok` once its window
/// is asked for. The ask is detached by then.
pub fn shown(embeds: &Rc<RefCell<Embeds>>, embed: EmbedId, ev: &ParentEvent) -> Option<Result<(), String>> {
    let answer = match ev {
        ParentEvent::Message { embed: e, bytes } if *e == embed => match limen::picker::ToParent::decode(bytes) {
            Some(limen::picker::ToParent::Done { files: 0 }) => Ok(()),
            Some(limen::picker::ToParent::Failed { why }) => Err(why),
            _ => Err("an odd answer from Files".into()),
        },
        ParentEvent::ChildLost { embed: e } | ParentEvent::Detached { embed: e } | ParentEvent::Dropped { embed: e } if *e == embed =>
            Err("Files went away".into()),
        _ => return None,
    };
    let _ = embeds.borrow_mut().detach_embed(embed);
    Some(answer)
}
