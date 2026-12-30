//! A Ludus level under an editor's hands (docs/spec/ludus.md §9.38, §9.39, §9.42).
//!
//! [`take`] brings a cooked level out of a workspace, which is not trusted,
//! into a folder of the editor's own. [`Editor`] shows it through the
//! game's renderer, placed as the game places it, with no step of the
//! simulation run: nothing falls while it is looked at. The person looks
//! round it with the mouse over the picture, and chooses a piece there or
//! by its name. Handles on the chosen one move, turn and size it; where a
//! drag leaves it is told, for the level's text, which is the truth of it.
//! So is what is asked for there: a copy, a removal, a light.
//! [`Editor::arrange`] shows what a text says of places, lights, finishes, the
//! sky, the sun and the view, and of what is new or gone, before any cook.

mod editor;
mod eye;
mod hand;
mod said;
mod take;
mod under;

pub use editor::{Ask, Did, Editor, Which, MOST};
pub use eye::Eye;
pub use hand::{Tool, SNAP_DEGREES, SNAP_METRES, SNAP_SIZE};
pub use take::{take, Folder, Bounds, Taken};
