//! A Ludus level under an editor's hands (docs/spec/ludus.md §9.38).
//!
//! [`take`] brings a cooked level out of a workspace, which is not trusted,
//! into a folder of the editor's own. [`Editor`] shows it through the
//! game's renderer, placed as the game places it, with no step of the
//! simulation run: nothing falls while it is looked at. The person looks
//! round it with the mouse over the picture, and chooses a piece there or
//! by its name.

mod editor;
mod eye;
mod take;

pub use editor::{Did, Editor};
pub use eye::Eye;
pub use take::{take, Folder, Bounds, Taken};
