//! Atrium Diagram (`atrium-diagram`): Officina's native vector diagramming app
//! (`docs/spec/officina-diagram.md`).
//!
//! Architecture:
//! - [`doc`]: open diagram state, undo/redo history, `LivePreview`, and persona-overlay autosave/recovery.
//! - [`files`]: native `.odiagram`/`.ostencil` codec, `sealed` encryption, and jailed `officina-convert` import.
//! - [`decode`]: worker-backed picture decode and viewport-capped (`<= 4096x4096`) 256 MiB LRU raster cache.
//! - [`clipboard`]: Tabula multi-format clipboard (native `ClipboardBundle`, SVG, PNG, plain text).
//! - [`print`]: Prelum printing (`Printing` + `Relayout`) and PDF export.
//! - [`render`]: Fresco-safe renderer obeying all 6 userspace rules (`f64` camera, `FILL_MAX_COORD`, `ISOLATE_DEPTH`, batched adaptive grid, `TURN_MIN_DET`, capped raster cache).
//! - [`canvas`]: vector canvas tools, hit-testing, handles, ports, smart guides, live connector routing, and in-group editing.
//! - [`frame`]: inline rich text editing on shapes and connectors.
//! - [`stencil_dock`]: collapsible left Stencil, Layer, and Page Tabs dock (with 7 built-in packs + custom stencils).
//! - [`inspector`]: right-hand contextual Style, Geometry, Connector, Layer, Shape Data, and ShapeSheet inspector.
//! - [`palette`]: fuzzy-searchable Command Palette (`Cmd+K` / `Ctrl+K`).
//! - [`app`]: top-level Pergola `DiagramApp` view, toolbar, keyboard shortcuts, and Monstrator hyperlink dispatch.

pub mod app;
pub mod canvas;
pub mod clipboard;
pub mod decode;
pub mod doc;
pub mod files;
pub mod find;
pub mod frame;
pub mod inspector;
pub mod palette;
pub mod print;
pub mod render;
pub mod ribbon;
pub mod stencil_dock;

pub use app::{Cmd, DiagramApp, Ui, PICKER_SLOT};
