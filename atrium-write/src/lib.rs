//! atrium-write, Atrium's word processor (docs/spec/officina.md §7).
//!
//! [`doc`] holds the document: the editor (text, undo, pages) and the
//! autosave journal a crash is recovered from. [`app`] is the window: toolbar,
//! pages through Pergola's `RichTextEditor`, status line. [`files`] says what
//! a file is by its name.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod app;
pub mod autocorrect;
pub mod chrome;
pub mod clipboard;
pub mod doc;
pub mod files;
pub mod page_look;
pub mod para;
pub mod refs;
pub mod table;
pub mod tools_bar;
