//! Widget vocabulary — the composable primitives apps assemble.
//!
//! Each widget is a `View`. Apps construct widgets by value, hold
//! them in their own structures, and let the toolkit's `App::tick`
//! drive them. Widget code reads its own state via `Mutable<T>` (sync)
//! and emits nodes via `Ctx`.
//!
//! Phase 5 ships:
//!   - `Button` — clickable rect with optional text label
//!   - `TextField` — editable single-line text
//!
//! Both reference theme tokens exclusively (no raw colors, sizes, or
//! radii) per `docs/design/atrium-visual-language.md` §10.

pub mod basics;
pub mod button;
pub mod canvas;
pub mod chip;
pub mod code_grid;
pub mod choice;
pub mod color_picker;
pub mod credential_field;
pub mod grid_view;
pub mod group;
pub mod label;
pub mod phosphor;
pub mod picker;
pub mod place;
pub mod popup;
pub mod scroll_view;
pub mod slider;
pub mod split_button;
pub mod stepper;
pub mod text_field;
pub mod toolbar;
pub mod virtual_list;

pub use basics::{Avatar, Divider, Dot, ProgressBar};
pub use button::Button;
pub use canvas::{Canvas, CanvasEvent, Item as CanvasItem};
pub use chip::{Chip, ListRow};
pub use code_grid::{CodeGrid, CodeView, OtherKey};
pub use choice::{Check, Checkbox, RadioGroup, SegmentItem, Segmented, TabItem, Tabs, Toggle};
pub use color_picker::{ColorSwatch, ColorSwatchGrid, ColorWell};
pub use credential_field::{CredentialField, CredentialState};
pub use grid_view::{CellAlign, CellIcon, CellVAlign, CellRange, CellView, Dash, EditMode, Spark, SparkStyle, spark_shapes, GridAction, GridFloat, GridSource, GridState, GridView};
pub use group::{GroupBox, Section};
pub use label::{Glyph, Label};
pub use picker::{PickerCard, VisualPickerGrid};
pub use popup::{Dialog, DialogButton, Dropdown, Mark, Menu, MenuButton, MenuItem, MenuState, PanelButton, PanelContent, TriggerIcon, PANEL_PADDING};
pub use scroll_view::{ScrollState, ScrollView};
pub use slider::Slider;
pub use split_button::SplitButton;
pub use stepper::Stepper;
pub use text_field::TextField;
pub use toolbar::{ToolItem, Toolbar};
pub use virtual_list::VirtualList;

fn parse_srgb_hex(hex: &str) -> [u8; 3] {
    let s = hex.strip_prefix('#').unwrap_or(hex);
    [
        u8::from_str_radix(&s[0..2], 16).unwrap_or(0),
        u8::from_str_radix(&s[2..4], 16).unwrap_or(0),
        u8::from_str_radix(&s[4..6], 16).unwrap_or(0),
    ]
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let v = (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)).round();
    v.clamp(0.0, 255.0) as u8
}

/// Paint the Atrium §4 architectural cool-stone wallpaper gradient and `64 px`
/// hairline grid for the active theme (`Light` / `Dark`).
pub fn draw_wallpaper(ctx: &mut crate::view::Ctx, w: f32, h: f32) {
    use crate::color::Color;
    use crate::geom::Rect;
    use crate::node::Node;
    use crate::theme::shell;

    if w <= 0.0 || h <= 0.0 {
        return;
    }

    let mode = ctx.theme.mode;
    let stops = shell::wallpaper_stops(mode);
    const BANDS: usize = 24;
    let band_h = h / BANDS as f32;
    for i in 0..BANDS {
        let frac = (i as f32 + 0.5) / BANDS as f32;
        let fill = if stops.len() < 2 {
            shell::wallpaper_flat(mode)
        } else {
            let mut seg = (stops[0], stops[stops.len() - 1]);
            for win in stops.windows(2) {
                seg = (win[0], win[1]);
                if frac <= win[1].0 {
                    break;
                }
            }
            let span = (seg.1 .0 - seg.0 .0).max(f32::EPSILON);
            let local_t = ((frac - seg.0 .0) / span).clamp(0.0, 1.0);
            let c0 = parse_srgb_hex(seg.0 .1);
            let c1 = parse_srgb_hex(seg.1 .1);
            Color::from_srgb8(
                lerp_u8(c0[0], c1[0], local_t),
                lerp_u8(c0[1], c1[1], local_t),
                lerp_u8(c0[2], c1[2], local_t),
            )
        };
        let y0 = (i as f32 * band_h).floor();
        let y1 = if i + 1 == BANDS { h } else { ((i + 1) as f32 * band_h).ceil() };
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, y0, w, (y1 - y0).max(1.0)),
            fill,
            radius: 0.0,
        });
    }

    let line = shell::grid_line(mode);
    let step = shell::GRID_STEP.max(8.0);
    let mut gx = step;
    while gx < w {
        ctx.add(Node::Rect {
            rect: Rect::new(gx, 0.0, 1.0, h),
            fill: line,
            radius: 0.0,
        });
        gx += step;
    }
    let mut gy = step;
    while gy < h {
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, gy, w, 1.0),
            fill: line,
            radius: 0.0,
        });
        gy += step;
    }
}

#[cfg(test)]
mod wallpaper_tests {
    use super::draw_wallpaper;
    use crate::app::App;
    use crate::node::Node;
    use crate::theme::{shell, Semantic};
    use crate::view::{Ctx, View};

    struct WallpaperOnly;
    impl View for WallpaperOnly {
        fn render(&self, ctx: &mut Ctx) {
            draw_wallpaper(ctx, 256.0, 192.0);
        }
    }

    #[test]
    fn draws_light_and_dark_architectural_wallpaper_with_64px_grid() {
        let mut light = App::new(WallpaperOnly).with_theme(Semantic::LIGHT);
        light.tick();
        let light_rects: Vec<_> = light
            .tree()
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Rect { rect, fill, .. } => Some((*rect, *fill)),
                _ => None,
            })
            .collect();
        // 24 vertical bands + 3 vertical grid lines (64, 128, 192) + 2 horizontal (64, 128)
        assert_eq!(light_rects.len(), 24 + 3 + 2);
        assert_eq!(light_rects[24].1, shell::grid_line(crate::theme::Mode::Light));
        assert!(light_rects[0].1.relative_luminance() > light_rects[23].1.relative_luminance());

        let mut dark = App::new(WallpaperOnly).with_theme(Semantic::DARK);
        dark.tick();
        let dark_rects: Vec<_> = dark
            .tree()
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Rect { rect, fill, .. } => Some((*rect, *fill)),
                _ => None,
            })
            .collect();
        assert_eq!(dark_rects.len(), 29);
        assert_eq!(dark_rects[24].1, shell::grid_line(crate::theme::Mode::Dark));
        assert!(light_rects[0].1.relative_luminance() > dark_rects[0].1.relative_luminance());
    }
}
