//! `InspectorShell` (alias `InspectorTabs`) — reusable scrollable right
//! inspector shell (`docs/design/atrium-visual-language.md`,
//! `docs/spec/officina-ui.md` §3.1, §5.1).
//!
//! - Standardized `248 px` panel (`bg_surface`, `1 px border_default` left hairline).
//! - `32 px` header with compact `Tabs` (e.g. `Style | Arrange | Data`, or a
//!   single tab for simple detail panes) + `×` close ghost icon button (`14 pt`).
//! - Body wrapped in [`pergola::widgets::ScrollView`] so sections scroll
//!   smoothly at `720 px` height and never silently clip.
//! - [`InspectorSection`] helper for collapsible (or always-open) sections
//!   headed by `11 pt` (`type_size::XS`) Semibold uppercase labels and
//!   [`Divider::horizontal`], with `FlexStyle { free: true }` on its header so
//!   child caret + title nodes track flex translation cleanly.

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::geom::{Axis, Rect};
use pergola::layout::{Align, FlexStyle};
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::{phosphor, Divider, ScrollState, ScrollView, TabItem, Tabs};
use pergola::Color;

/// Standard width of the contextual right inspector (`248 px`).
pub const INSPECTOR_WIDTH: f32 = 248.0;
/// Height of the inspector tab header strip (`32 px`).
pub const INSPECTOR_HEADER_H: f32 = 32.0;

/// Persistent UI state for [`InspectorShell`] / [`InspectorTabs`].
#[derive(Clone)]
pub struct InspectorState {
    pub open: Mutable<bool>,
    pub active_tab: Mutable<usize>,
    pub scroll: Mutable<ScrollState>,
}

impl InspectorState {
    pub fn new(initially_open: bool) -> Self {
        Self {
            open: Mutable::new(initially_open),
            active_tab: Mutable::new(0),
            scroll: Mutable::new(ScrollState::default()),
        }
    }

    pub fn with_dirty(initially_open: bool, dirty: Arc<AtomicBool>) -> Self {
        Self {
            open: Mutable::with_dirty(initially_open, dirty.clone()),
            active_tab: Mutable::with_dirty(0, dirty.clone()),
            scroll: Mutable::with_dirty(ScrollState::default(), dirty),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.get()
    }

    pub fn set_open(&self, open: bool) {
        self.open.set(open);
    }

    pub fn toggle(&self) {
        self.open.set(!self.open.get());
    }

    pub fn select_tab(&self, idx: usize) {
        self.active_tab.set(idx);
        // Reset vertical scroll to top when switching inspector tabs.
        let mut sc = self.scroll.get();
        sc.physics.set_position(0.0);
        self.scroll.set(sc);
    }
}

impl Default for InspectorState {
    fn default() -> Self {
        Self::new(false)
    }
}

/// One tab inside [`InspectorShell`], carrying its header metadata and body
/// renderer (which receives `inner_w`, the usable column width inside padding).
pub struct InspectorTab {
    pub item: TabItem,
    body: Rc<dyn Fn(&mut Ctx, f32)>,
}

impl InspectorTab {
    pub fn new(label: impl Into<String>, body: impl Fn(&mut Ctx, f32) + 'static) -> Self {
        Self {
            item: TabItem::new(label),
            body: Rc::new(body),
        }
    }

    pub fn icon(mut self, ch: char) -> Self {
        self.item = self.item.icon(ch);
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.item = self.item.tooltip(tip);
        self
    }
}

/// Reusable scrollable right-hand inspector shell (`248 px`, `32 px` compact
/// `Tabs` header + `×` close + `ScrollView` body).
pub struct InspectorTabs {
    pub state: InspectorState,
    pub rect: Rect,
    pub tabs: Vec<InspectorTab>,
    pub show_close: bool,
    on_close: Option<Rc<dyn Fn()>>,
    on_tab_change: Option<Rc<dyn Fn(usize)>>,
}

/// Canonical OS-wide alias for [`InspectorTabs`].
pub type InspectorShell = InspectorTabs;

impl InspectorTabs {
    pub fn new(state: InspectorState, rect: Rect, tabs: Vec<InspectorTab>) -> Self {
        let r = if rect.w() > 0.0 {
            rect
        } else {
            Rect::new(rect.x(), rect.y(), INSPECTOR_WIDTH, rect.h())
        };
        Self {
            state,
            rect: r,
            tabs,
            show_close: true,
            on_close: None,
            on_tab_change: None,
        }
    }

    /// Convenience constructor for a single-tab inspector pane (e.g. Details /
    /// Info / Metadata).
    pub fn single(
        state: InspectorState,
        rect: Rect,
        title: impl Into<String>,
        body: impl Fn(&mut Ctx, f32) + 'static,
    ) -> Self {
        Self::new(state, rect, vec![InspectorTab::new(title, body)])
    }

    pub fn show_close(mut self, on: bool) -> Self {
        self.show_close = on;
        self
    }

    pub fn on_close(mut self, f: impl Fn() + 'static) -> Self {
        self.on_close = Some(Rc::new(f));
        self
    }

    pub fn on_tab_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_tab_change = Some(Rc::new(f));
        self
    }
}

impl View for InspectorTabs {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        if !self.state.is_open() {
            return;
        }
        let t = ctx.theme;
        let r = self.rect;
        if r.w() <= 0.0 || r.h() <= 0.0 {
            return;
        }

        // Outer surface (`bg_surface`) + 1 px left hairline (`border_default`).
        ctx.add(Node::Rect {
            rect: r,
            fill: t.bg_surface(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(r.x(), r.y(), stroke::DEFAULT, r.h()),
            fill: t.border_default(),
            radius: 0.0,
        });

        // Header strip (`32 px`) with bottom hairline.
        let hdr_h = INSPECTOR_HEADER_H.min(r.h());
        ctx.add(Node::Rect {
            rect: Rect::new(
                r.x() + stroke::DEFAULT,
                r.y() + hdr_h - stroke::DEFAULT,
                (r.w() - stroke::DEFAULT).max(1.0),
                stroke::DEFAULT,
            ),
            fill: t.border_default(),
            radius: 0.0,
        });

        let close_reserve = if self.show_close { 28.0 } else { 0.0 };
        let tabs_x = r.x() + stroke::DEFAULT + space::SM;
        let tabs_w = (r.w() - stroke::DEFAULT - space::SM - space::XS - close_reserve).max(1.0);
        let tab_items: Vec<TabItem> = self.tabs.iter().map(|tb| tb.item.clone()).collect();

        if !tab_items.is_empty() {
            let st_tab = self.state.clone();
            let user_cb = self.on_tab_change.clone();
            Tabs::items(self.state.active_tab.clone(), tab_items)
                .compact()
                .at(tabs_x, r.y())
                .width(tabs_w)
                .height(hdr_h)
                .on_change(move |idx| {
                    let mut sc = st_tab.scroll.get();
                    sc.physics.set_position(0.0);
                    st_tab.scroll.set(sc);
                    if let Some(cb) = &user_cb {
                        cb(idx);
                    }
                })
                .render(ctx);
        }

        if self.show_close {
            let close_sz = 22.0;
            let cx = r.x() + r.w() - space::XS - close_sz;
            let cy = r.y() + (hdr_h - close_sz) / 2.0;
            let close_r = Rect::new(cx, cy, close_sz, close_sz);
            let hit = ctx.add(Node::Rect {
                rect: close_r,
                fill: Color::TRANSPARENT,
                radius: radius::XS,
            });
            let hov = ctx.is_hovered(hit);
            let prs = ctx.is_pressed(hit);
            let bg = if prs {
                t.state_pressed()
            } else if hov {
                t.state_hover()
            } else {
                Color::TRANSPARENT
            };
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                *fill = bg;
            }
            let ic_st = TextStyle {
                family: font::ICONS.into(),
                size: 14.0,
                weight: Weight::Regular,
                color: if hov || prs {
                    t.text_primary()
                } else {
                    t.text_secondary()
                },
            };
            let gm = Node::measure_text(&phosphor::X.to_string(), &ic_st);
            ctx.tree.insert(
                Some(hit),
                Node::Text {
                    rect: Rect::new(
                        cx + (close_sz - gm.w) / 2.0,
                        cy + (close_sz - gm.h) / 2.0,
                        gm.w,
                        gm.h,
                    ),
                    content: phosphor::X.to_string(),
                    style: ic_st,
                },
            );
            let st_close = self.state.clone();
            let user_close = self.on_close.clone();
            ctx.on_click(hit, move || {
                st_close.set_open(false);
                if let Some(cb) = &user_close {
                    cb();
                }
            });
            ctx.focusable(hit);
            ctx.tooltip(hit, "Close Inspector");
        }

        // Scrollable body (`ScrollView`)
        let body_h = (r.h() - hdr_h).max(0.0);
        if body_h <= 0.0 || self.tabs.is_empty() {
            return;
        }
        let body_r = Rect::new(
            r.x() + stroke::DEFAULT,
            r.y() + hdr_h,
            (r.w() - stroke::DEFAULT).max(1.0),
            body_h,
        );
        let active_idx = self
            .state
            .active_tab
            .get()
            .min(self.tabs.len().saturating_sub(1));
        let Some(tab) = self.tabs.get(active_idx) else {
            return;
        };

        let body_fn = tab.body.clone();
        let inner_w = (body_r.w() - 2.0 * space::SM).max(1.0);
        let content_view = Draw(move |ctx: &mut Ctx| {
            let stack = ctx.push(Node::stack(
                Axis::Vertical,
                Rect::new(0.0, 0.0, body_r.w(), 0.0),
                space::SM,
            ));
            ctx.set_flex(
                stack,
                FlexStyle {
                    padding: space::SM,
                    align: Align::Stretch,
                    ..FlexStyle::default()
                },
            );
            body_fn(ctx, inner_w);
            ctx.pop();
        });

        ScrollView::new(self.state.scroll.clone(), body_r, content_view)
            .backdrop(t.bg_surface())
            .render(ctx);
    }
}

/// Collapsible (or always-open) section helper for [`InspectorShell`] bodies.
///
/// Renders an `11 pt` (`type_size::XS`) Semibold uppercase section header with
/// an optional collapse chevron (`CARET_DOWN` / `CARET_RIGHT`, `14 pt`) and a
/// trailing `Divider::horizontal`, followed by the section's content when open.
pub struct InspectorSection {
    pub title: String,
    pub width: f32,
    pub show_divider: bool,
    collapsed: Option<Mutable<bool>>,
}

impl InspectorSection {
    pub fn new(title: impl Into<String>, width: f32) -> Self {
        Self {
            title: title.into(),
            width: width.max(1.0),
            show_divider: true,
            collapsed: None,
        }
    }

    /// Makes the section header clickable to collapse/expand its content.
    pub fn collapsible(mut self, collapsed: Mutable<bool>) -> Self {
        self.collapsed = Some(collapsed);
        self
    }

    pub fn show_divider(mut self, on: bool) -> Self {
        self.show_divider = on;
        self
    }

    /// Renders the section inside an Inspector vertical stack.
    pub fn show(&self, ctx: &mut Ctx, content: impl FnOnce(&mut Ctx)) {
        let t = ctx.theme;
        let is_collapsed = self.collapsed.as_ref().is_some_and(|c| c.get());

        let sec = ctx.push(Node::stack(
            Axis::Vertical,
            Rect::new(0.0, 0.0, self.width, 0.0),
            space::XS,
        ));
        ctx.set_flex(
            sec,
            FlexStyle {
                align: Align::Stretch,
                ..FlexStyle::default()
            },
        );

        // Header row (`22 px` tall, uppercase `11 pt` XS Semibold).
        // Mark `free: true` so taffy shifts its child `Node::Text`s (caret + title)
        // along with the header rect inside the enclosing vertical `Node::Stack`.
        let hdr_r = Rect::new(0.0, 0.0, self.width, 22.0);
        let hdr = ctx.add(Node::Rect {
            rect: hdr_r,
            fill: Color::TRANSPARENT,
            radius: radius::XS,
        });
        ctx.set_flex(
            hdr,
            FlexStyle {
                free: true,
                ..FlexStyle::default()
            },
        );
        let hov = self.collapsed.is_some() && ctx.is_hovered(hdr);
        if hov {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hdr) {
                *fill = t.state_hover();
            }
        }

        let mut tx = 0.0;
        if let Some(col_state) = &self.collapsed {
            let ch = if is_collapsed {
                phosphor::CARET_RIGHT
            } else {
                phosphor::CARET_DOWN
            };
            let ic_st = TextStyle {
                family: font::ICONS.into(),
                size: 14.0,
                weight: Weight::Regular,
                color: t.text_tertiary(),
            };
            let gm = Node::measure_text(&ch.to_string(), &ic_st);
            ctx.tree.insert(
                Some(hdr),
                Node::Text {
                    rect: Rect::new(2.0, (hdr_r.h() - gm.h) / 2.0, gm.w, gm.h),
                    content: ch.to_string(),
                    style: ic_st,
                },
            );
            tx = 2.0 + gm.w + space::XXS;

            let c = col_state.clone();
            ctx.on_click(hdr, move || c.set(!c.get()));
            ctx.focusable(hdr);
        }

        let upper = self.title.to_uppercase();
        let title_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_secondary(),
        };
        let tm = Node::measure_text(&upper, &title_st);
        ctx.tree.insert(
            Some(hdr),
            Node::Text {
                rect: Rect::new(
                    tx,
                    (hdr_r.h() - tm.h) / 2.0,
                    tm.w.min((self.width - tx).max(1.0)),
                    tm.h,
                ),
                content: upper,
                style: title_st,
            },
        );

        if !is_collapsed {
            content(ctx);
        }

        if self.show_divider {
            Divider::horizontal(self.width).render(ctx);
        }

        ctx.pop();
    }
}
