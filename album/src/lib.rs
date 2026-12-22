//! Album (contacts.md): one persona's contacts. `card` is the model and
//! its bounds, `store` keeps it on disk, `wire` is how Contacts asks.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod card;
pub mod store;
pub mod wire;
