//! Contacts (contacts.md): the person's address book for one persona,
//! kept by that persona's Album. C0 is the `contacts` command; the window
//! comes in C2.

pub mod cli;

/// Where Contacts (and its console) reach the persona's Album.
pub const SOCKET: &str = "/atrium/sockets/contacts/contacts.sock";
