//! The print sheet drawn (printing.md §5.2): previews on the left, the
//! printer and its options on the right, Cancel and Print at the bottom.
//! Everything is placed at fixed positions in the sheet's fixed size, so
//! the Print button (the press frescod counts) never moves under a pointer.

use atrium_chrome::{truncate_to_width, AppMark, APP_MARK_SIZE};
use pergola::geom::Rect;
use pergola::node::{Image, Node};
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, ScrollState, ScrollView, Segmented, Stepper};
use pergola::{Button, Color, Draw, FlexStyle, Mutable, TextField, TextStyle};
use prelum_ipp_codec::ops::Sides;

use crate::sheet::{Dest, PinChoice, Sheet, Tone, MAX_COPIES};

/// The sheet's size in points: limen's catalogue row for `print`.
pub const W: f32 = 760.0;
pub const H: f32 = 540.0;
const PAD: f32 = 20.0;
const LEFT_W: f32 = 300.0;
const RIGHT_X: f32 = PAD + LEFT_W + PAD;
const RIGHT_W: f32 = W - RIGHT_X - PAD;
const LABEL_W: f32 = 104.0;
const ROW: f32 = 28.0;
const MAX_ROWS: usize = 5;
const OPT: f32 = 30.0;
const CTRL_H: f32 = 26.0;
const OPTS_GAP_ABOVE_PIN: f32 = 8.0;
const OPTS_PAD_X: f32 = 4.0;
const OPTS_PAD_Y: f32 = 4.0;
const OPTIONS_SCROLL_KEY: u64 = 0x5052_454C_4F50_5453;
const PIN_Y: f32 = 422.0;
const ICON_SIZE: f32 = 14.0;
const NAV_BTN_W: f32 = 32.0;
const STEPPER_W: f32 = 108.0;

/// Where Print is: the guard frescod watches (printing.md §5.2).
pub fn print_button() -> Rect {
    Rect::new(W - PAD - 120.0, H - PAD - 32.0, 120.0, 32.0)
}

pub fn pin_slot() -> Rect {
    Rect::new(RIGHT_X + 126.0, PIN_Y, 194.0, 36.0)
}

fn cancel_button() -> Rect {
    Rect::new(W - PAD - 120.0 - 12.0 - 104.0, H - PAD - 32.0, 104.0, 32.0)
}

/// What the person did that the sheet's loop acts on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Asked {
    /// A press on Print, with frescod's token for it (none: synthetic).
    pub print: Option<Option<fresco_protocol::activation::Token>>,
    pub cancel: bool,
    pub toggle_pin: bool,
    pub open_login: bool,
}

#[derive(Clone)]
pub struct SheetView {
    pub sheet: Mutable<Sheet>,
    pub range: Mutable<TextEdit>,
    pub login_account: Mutable<TextEdit>,
    pub asked: Mutable<Asked>,
    /// The previews, ready to draw, by sheet number.
    pub pictures: Mutable<Vec<(u32, Image)>>,
    /// Scroll state for the options block when 4–5 printers or the page-range
    /// field make the options taller than the room above `PIN_Y - 8`.
    pub scroll: Mutable<ScrollState>,
}

fn style(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

fn icon_style(color: Color) -> TextStyle {
    TextStyle { family: font::ICONS.into(), size: ICON_SIZE, weight: Weight::Regular, color }
}

fn edit(s: &Mutable<Sheet>, f: impl FnOnce(&mut Sheet)) {
    let mut v = s.get_cloned();
    f(&mut v);
    s.set(v);
}

impl SheetView {
    pub fn new(sheet: Mutable<Sheet>) -> SheetView {
        let mut sc = ScrollState::default();
        sc.fixed_zoom = true;
        SheetView {
            range: sheet.sibling(TextEdit::new("")),
            login_account: sheet.sibling(TextEdit::new("")),
            asked: sheet.sibling(Asked::default()),
            pictures: sheet.sibling(Vec::new()),
            scroll: sheet.sibling(sc),
            sheet,
        }
    }

    fn text(&self, ctx: &mut Ctx, x: f32, y: f32, w: f32, s: &str, st: TextStyle) {
        let m = Node::measure_text(s, &st);
        ctx.add(Node::Text { rect: Rect::new(x, y, w.min(m.w.max(1.0)), m.h), content: s.into(), style: st });
    }

    fn subheading(&self, ctx: &mut Ctx, x: f32, y: f32, icon: char, title: &str) {
        let t = ctx.theme;
        let ic_st = icon_style(t.accent_fg());
        let ic_s = icon.to_string();
        let ic_m = Node::measure_text(&ic_s, &ic_st);
        let txt_st = style(type_size::SM, Weight::Semibold, t.text_primary());
        let max_w = (RIGHT_W - ic_m.w - space::XS).max(24.0);
        let shown = truncate_to_width(title, &txt_st, max_w);
        let txt_m = Node::measure_text(&shown, &txt_st);
        let line_h = ic_m.h.max(txt_m.h);
        ctx.add(Node::Text {
            rect: Rect::new(x, y + (line_h - ic_m.h) * 0.5, ic_m.w, ic_m.h),
            content: ic_s,
            style: ic_st,
        });
        self.text(ctx, x + ic_m.w + space::XS, y + (line_h - txt_m.h) * 0.5, max_w, &shown, txt_st);
    }

    fn option_label(&self, ctx: &mut Ctx, y: f32, label: &str) {
        let st = style(type_size::SM, Weight::Regular, ctx.theme.text_secondary());
        let m = Node::measure_text(label, &st);
        self.text(ctx, RIGHT_X, y + (CTRL_H - m.h) * 0.5, LABEL_W, label, st);
    }

    /// A segmented option: `labels`, the chosen one, and what a choice does.
    fn choice(&self, ctx: &mut Ctx, y: f32, label: &str, labels: &[&str], chosen: usize, set: impl Fn(&mut Sheet, usize) + 'static) {
        self.option_label(ctx, y, label);
        let s = self.sheet.clone();
        Segmented::new(self.sheet.sibling(chosen), labels.iter().copied())
            .compact()
            .height(CTRL_H)
            .at(RIGHT_X + LABEL_W, y)
            .width(RIGHT_W - LABEL_W)
            .on_change(move |i| edit(&s, |v| set(v, i)))
            .render(ctx);
    }

    fn options_content_height(s: &Sheet) -> f32 {
        let mut rows = 4usize; // Pages, Paper, Per sheet, Scale
        if s.offers_copies() {
            rows += 1;
        }
        if !s.all_pages {
            rows += 1;
        }
        if s.offers_color() {
            rows += 1;
        }
        if s.offers_duplex() {
            rows += 1;
        }
        if s.can_relayout {
            rows += 1;
        }
        OPTS_PAD_Y + rows as f32 * OPT
    }

    fn options(&self, ctx: &mut Ctx, s: &Sheet, mut y: f32) -> f32 {
        if s.offers_copies() {
            self.option_label(ctx, y, "Copies");
            let st = self.sheet.clone();
            let copies = self.sheet.sibling(s.copies.clamp(1, MAX_COPIES) as f64);
            Stepper::new(copies, 1.0, MAX_COPIES as f64, 1.0)
                .compact()
                .height(CTRL_H)
                .at(RIGHT_X + LABEL_W, y)
                .width(STEPPER_W)
                .tooltip("Copies")
                .on_change(move |n| {
                    let c = (n.round() as u32).clamp(1, MAX_COPIES);
                    edit(&st, |v| v.copies = c);
                })
                .render(ctx);
            y += OPT;
        }

        self.choice(ctx, y, "Pages", &["All", "Some"], if s.all_pages { 0 } else { 1 }, |v, i| v.all_pages = i == 0);
        if !s.all_pages {
            // The range field sits over the right half of its own row below Pages.
            y += OPT;
            let mut range = TextField::new(self.range.clone())
                .placeholder("1-3, 5")
                .at(RIGHT_X + LABEL_W, y)
                .width(RIGHT_W - LABEL_W);
            range.rect.size.h = CTRL_H;
            range.render(ctx);
        }
        y += OPT;
        if s.offers_color() {
            self.choice(ctx, y, "Colour", &["Colour", "Black and white"], s.gray as usize, |v, i| v.gray = i == 1);
            y += OPT;
        }
        if s.offers_duplex() {
            let at = match s.sides {
                Sides::OneSided => 0,
                Sides::TwoSidedLongEdge => 1,
                Sides::TwoSidedShortEdge => 2,
            };
            self.choice(ctx, y, "Two-sided", &["Off", "Long edge", "Short edge"], at, |v, i| {
                v.sides = [Sides::OneSided, Sides::TwoSidedLongEdge, Sides::TwoSidedShortEdge][i.min(2)];
            });
            y += OPT;
        }
        let papers = s.papers();
        let labels: Vec<&str> = papers.iter().map(|p| p.1).collect();
        let at = papers.iter().position(|p| p.0 == s.media).unwrap_or(0);
        self.choice(ctx, y, "Paper", &labels, at, move |v, i| {
            if let Some(p) = papers.get(i) {
                v.media = p.0.into();
            }
        });
        y += OPT;
        if s.can_relayout {
            self.choice(ctx, y, "Orientation", &["Portrait", "Landscape"], s.landscape as usize, |v, i| v.landscape = i == 1);
            y += OPT;
        }
        let per = [1u8, 2, 4];
        self.choice(ctx, y, "Per sheet", &["1 page", "2 pages", "4 pages"], per.iter().position(|p| *p == s.per_sheet).unwrap_or(0), move |v, i| v.per_sheet = per[i.min(2)]);
        y += OPT;
        self.choice(ctx, y, "Scale", &["Actual size", "Fit to paper"], s.fit as usize, |v, i| v.fit = i == 1);
        y + OPT
    }

    fn preview(&self, ctx: &mut Ctx, s: &Sheet) {
        let t = ctx.theme;
        let area = Rect::new(PAD, PAD, LEFT_W, H - 2.0 * PAD - 44.0);
        // Recessed preview stage: 1 px border_default frame around bg_surface.
        ctx.add(Node::Rect { rect: area, fill: t.border_default(), radius: radius::MD });
        ctx.add(Node::Rect {
            rect: Rect::new(
                area.x() + stroke::DEFAULT,
                area.y() + stroke::DEFAULT,
                area.w() - 2.0 * stroke::DEFAULT,
                area.h() - 2.0 * stroke::DEFAULT,
            ),
            fill: t.bg_surface(),
            radius: (radius::MD - stroke::DEFAULT).max(0.0),
        });
        let pics = self.pictures.get_cloned();
        match pics.iter().find(|(n, _)| *n == s.showing) {
            Some((_, img)) => {
                let (iw, ih) = (img.data().width as f32, img.data().height as f32);
                let k = ((area.w() - 24.0) / iw).min((area.h() - 24.0) / ih);
                let (w, h) = (iw * k, ih * k);
                let r = Rect::new(area.x() + (area.w() - w) / 2.0, area.y() + (area.h() - h) / 2.0, w, h);
                // The paper's edge, then the page.
                ctx.add(Node::Rect {
                    rect: Rect::new(r.x() - stroke::DEFAULT, r.y() - stroke::DEFAULT, r.w() + 2.0 * stroke::DEFAULT, r.h() + 2.0 * stroke::DEFAULT),
                    fill: t.border_default(),
                    radius: 0.0,
                });
                ctx.add(Node::Image { rect: r, image: img.clone() });
            }
            None => {
                let note = s.preview_note.clone().unwrap_or_else(|| "Preparing a preview…".into());
                let st = style(type_size::SM, Weight::Regular, t.text_tertiary());
                let shown = truncate_to_width(&note, &st, area.w() - 32.0);
                let m = Node::measure_text(&shown, &st);
                self.text(ctx, area.x() + (area.w() - m.w) / 2.0, area.y() + (area.h() - m.h) / 2.0, area.w() - 32.0, &shown, st);
            }
        }
        let y = H - PAD - 32.0;
        let can_prev = s.sheets > 1 && s.showing > 1;
        let can_next = s.sheets > 1 && s.showing < s.sheets;
        let st = self.sheet.clone();
        Button::secondary("Previous page")
            .icon(phosphor::CARET_LEFT)
            .icon_size(ICON_SIZE)
            .enabled(can_prev)
            .at(PAD, y)
            .width(NAV_BTN_W)
            .on_click(move || edit(&st, |v| v.step(-1)))
            .render(ctx);
        let st = self.sheet.clone();
        Button::secondary("Next page")
            .icon(phosphor::CARET_RIGHT)
            .icon_size(ICON_SIZE)
            .enabled(can_next)
            .at(PAD + LEFT_W - NAV_BTN_W, y)
            .width(NAV_BTN_W)
            .on_click(move || edit(&st, |v| v.step(1)))
            .render(ctx);
        let words = if s.sheets == 0 { String::new() } else { format!("Sheet {} of {}", s.showing, s.sheets) };
        if !words.is_empty() {
            let st = style(type_size::SM, Weight::Regular, t.text_secondary());
            let m = Node::measure_text(&words, &st);
            let avail = LEFT_W - 2.0 * NAV_BTN_W - 2.0 * space::XS;
            self.text(ctx, PAD + (LEFT_W - m.w.min(avail)) / 2.0, y + (32.0 - m.h) / 2.0, avail, &words, st);
        }
    }

    fn printers(&self, ctx: &mut Ctx, s: &Sheet, mut y: f32) -> f32 {
        let t = ctx.theme;
        if !s.listed {
            self.text(ctx, RIGHT_X, y + 6.0, RIGHT_W, "Looking for your printers…", style(type_size::SM, Weight::Regular, t.text_tertiary()));
            y += ROW;
        }
        // Keep the chosen row in view when the list is longer than the room.
        let skip = s.chosen.saturating_sub(MAX_ROWS - 1);
        for (i, d) in s.dests.iter().enumerate().skip(skip).take(MAX_ROWS) {
            let on = i == s.chosen;
            let r = Rect::new(RIGHT_X, y, RIGHT_W, ROW - 2.0);
            // Keep node count invariant across hover and selection states so
            // row NodeIds remain stable across frames.
            let row = ctx.push(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: radius::SM });
            let hovered = ctx.is_hovered(row);
            let row_fill = if on {
                t.accent_bg()
            } else if hovered {
                t.state_hover()
            } else {
                Color::TRANSPARENT
            };
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row) {
                *fill = row_fill;
            }
            ctx.add(Node::Rect {
                rect: Rect::new(r.x() + 2.0, r.y() + 4.0, 2.0, r.h() - 8.0),
                fill: if on { t.accent_mark() } else { Color::TRANSPARENT },
                radius: 1.0,
            });
            let (icon, name, mark) = match d {
                Dest::Saved(p) => {
                    let owner = if p.persona.is_empty() { "Personal" } else { p.persona.as_str() };
                    let mark = if p.shared { "Shared" } else if p.persona != s.persona { owner }
                        else if !p.tls { "Unencrypted" } else { "" };
                    (phosphor::PRINTER, p.name.clone(), mark)
                }
                Dest::Nearby(n) => (phosphor::BROADCAST, n.name.clone(), "Nearby"),
                Dest::SavePdf => (phosphor::FILE_PDF, "Save as PDF".into(), ""),
            };
            let ic_st = icon_style(if on { t.accent_fg() } else { t.text_secondary() });
            let ic_s = icon.to_string();
            let ic_m = Node::measure_text(&ic_s, &ic_st);
            ctx.add(Node::Text {
                rect: Rect::new(r.x() + 10.0, r.y() + (r.h() - ic_m.h) * 0.5, ic_m.w, ic_m.h),
                content: ic_s,
                style: ic_st,
            });
            let mark_st = style(type_size::XS, Weight::Regular, if on { t.accent_fg() } else { t.text_tertiary() });
            let mark_w = if mark.is_empty() { 0.0 } else { Node::measure_text(mark, &mark_st).w + space::XS };
            let name_x = r.x() + 10.0 + ic_m.w + space::XS;
            let name_max_w = (r.x() + r.w() - 10.0 - mark_w - name_x).max(24.0);
            let name_st = style(
                type_size::SM,
                if on { Weight::Semibold } else { Weight::Regular },
                if on { t.accent_fg() } else { t.text_primary() },
            );
            let name_shown = truncate_to_width(&name, &name_st, name_max_w);
            let name_m = Node::measure_text(&name_shown, &name_st);
            self.text(ctx, name_x, r.y() + (r.h() - name_m.h) * 0.5, name_max_w, &name_shown, name_st);
            if !mark.is_empty() {
                let m = Node::measure_text(mark, &mark_st);
                self.text(ctx, r.x() + r.w() - m.w - 10.0, r.y() + (r.h() - m.h) * 0.5, m.w, mark, mark_st);
            }
            ctx.pop();
            let st = self.sheet.clone();
            ctx.on_click(row, move || edit(&st, |v| v.choose(i)));
            y += ROW;
        }
        let (line, tone) = s.status();
        let color = match tone {
            Tone::Quiet => t.text_secondary(),
            Tone::Warning => t.warning_fg(),
            Tone::Error => t.danger_fg(),
        };
        let status_st = style(type_size::XS, Weight::Regular, color);
        let status_shown = truncate_to_width(&line, &status_st, RIGHT_W);
        self.text(ctx, RIGHT_X, y + 4.0, RIGHT_W, &status_shown, status_st);
        ctx.add(Node::Rect {
            rect: Rect::new(RIGHT_X, y + 20.0, RIGHT_W, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });
        y + 24.0
    }
}

impl View for SheetView {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let s = self.sheet.get_cloned();
        // Root window clear backdrop + §14.2 floating dialog surface (bg_elevated + 1 px border_default).
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, W, H), fill: t.bg_window(), radius: 0.0 });
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, W, H), fill: t.border_default(), radius: 0.0 });
        ctx.add(Node::Rect {
            rect: Rect::new(stroke::DEFAULT, stroke::DEFAULT, W - 2.0 * stroke::DEFAULT, H - 2.0 * stroke::DEFAULT),
            fill: t.bg_elevated(),
            radius: 0.0,
        });
        self.preview(ctx, &s);

        AppMark::new(phosphor::PRINTER, "Print").render_at(ctx, RIGHT_X, PAD);
        let head = if s.title.is_empty() { "Print".to_string() } else { format!("Print “{}”", s.title) };
        let title_st = style(type_size::MD, Weight::Semibold, t.text_primary());
        let title_x = RIGHT_X + APP_MARK_SIZE + space::XS;
        let title_max_w = RIGHT_W - APP_MARK_SIZE - space::XS;
        let title_shown = truncate_to_width(&head, &title_st, title_max_w);
        let title_m = Node::measure_text(&title_shown, &title_st);
        self.text(ctx, title_x, PAD + (APP_MARK_SIZE - title_m.h) * 0.5, title_max_w, &title_shown, title_st);
        ctx.add(Node::Rect {
            rect: Rect::new(RIGHT_X, PAD + APP_MARK_SIZE + 5.0, RIGHT_W, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        if s.login_printer.is_some() {
            if let Dest::Saved(printer) = s.dest() {
                self.subheading(ctx, RIGHT_X, 72.0, phosphor::LOCK_SIMPLE, &format!("Printer login for {}", printer.name));
            }
            self.text(ctx, RIGHT_X, PIN_Y - 49.0, LABEL_W, "Username", style(type_size::SM, Weight::Regular, t.text_secondary()));
            self.text(ctx, RIGHT_X, PIN_Y + 8.0, LABEL_W, "Password", style(type_size::SM, Weight::Regular, t.text_secondary()));
            TextField::new(self.login_account.clone()).placeholder("Printer username").at(RIGHT_X + 126.0, PIN_Y - 56.0).width(194.0).render(ctx);
        } else if s.pin_requested() {
            if let Dest::Saved(printer) = s.dest() {
                self.subheading(ctx, RIGHT_X, 72.0, phosphor::KEY, &format!("Job PIN for {}", printer.name));
            }
            let modes = [PinChoice::Once, PinChoice::Save, PinChoice::Saved];
            let selected = modes.iter().position(|&choice| choice == s.pin_choice).unwrap_or(0);
            self.choice(ctx, PIN_Y - 72.0, "Job PIN", &["Use once", "Save PIN", "Use saved PIN"], selected, move |s, i| {
                if s.working.is_none() {
                    s.pin_choice = modes[i];
                }
            });
            let hint = match s.pin_choice {
                PinChoice::Once => "Enter a PIN for this job.",
                PinChoice::Save => "Save this PIN in Arca and use it for this job.",
                PinChoice::Saved => "Print with the PIN saved for this printer and persona.",
            };
            self.text(ctx, RIGHT_X, PIN_Y - 27.0, RIGHT_W, hint, style(type_size::XS, Weight::Regular, t.text_secondary()));
        } else {
            let opts_top = self.printers(ctx, &s, PAD + 34.0);
            let opts_bottom = PIN_Y - OPTS_GAP_ABOVE_PIN;
            let opts_h = (opts_bottom - opts_top).max(0.0);
            if opts_h > 0.0 {
                let viewport = Rect::new(
                    RIGHT_X - OPTS_PAD_X,
                    opts_top,
                    RIGHT_W + 2.0 * OPTS_PAD_X,
                    opts_h,
                );
                let content_h = Self::options_content_height(&s);
                let max_scroll = (content_h - opts_h).max(0.0) as f64;
                let mut sc = self.scroll.get();
                if sc.physics.y > max_scroll {
                    sc.physics.set_max(max_scroll);
                    sc.physics.set_position(max_scroll);
                    self.scroll.set(sc);
                }
                let view = self.clone();
                let sheet_snap = s.clone();
                let body = Draw(move |ctx: &mut Ctx| {
                    let container = ctx.push(Node::vstack(
                        Rect::new(viewport.x(), viewport.y(), viewport.w(), content_h),
                        0.0,
                    ));
                    ctx.set_flex(container, FlexStyle { free: true, ..Default::default() });
                    let end_y = view.options(ctx, &sheet_snap, opts_top + OPTS_PAD_Y);
                    let actual_h = (end_y - opts_top).max(0.0);
                    if let Some(node) = ctx.tree.get_mut(container) {
                        node.set_rect(Rect::new(viewport.x(), viewport.y(), viewport.w(), actual_h));
                    }
                    ctx.pop();
                });
                ScrollView::new(self.scroll.clone(), viewport, body)
                    .backdrop(t.bg_elevated())
                    .key(OPTIONS_SCROLL_KEY)
                    .render(ctx);
            }
        }

        if let Some((n, tone)) = &s.notice {
            let c = match tone {
                Tone::Quiet => t.text_secondary(),
                Tone::Warning => t.warning_fg(),
                Tone::Error => t.danger_fg(),
            };
            let notice_st = style(type_size::XS, Weight::Regular, c);
            let shown = truncate_to_width(n, &notice_st, RIGHT_W);
            self.text(ctx, RIGHT_X, H - PAD - 32.0 - 24.0, RIGHT_W, &shown, notice_st);
        }
        if let Some(w) = s.working {
            self.text(ctx, RIGHT_X, H - PAD - 24.0, 140.0, w, style(type_size::SM, Weight::Regular, t.text_secondary()));
        }
        if s.login_printer.is_none() && matches!(s.dest(), Dest::Saved(p) if p.tls && p.uuid.is_some()) {
            let asked = self.asked.clone();
            let busy = s.working.is_some();
            let (label, lead) = if s.pin_requested() {
                ("Back", phosphor::CARET_LEFT)
            } else {
                ("Use PIN", phosphor::KEY)
            };
            Button::secondary(label)
                .lead(lead)
                .icon_size(ICON_SIZE)
                .enabled(!busy)
                .at(RIGHT_X, PIN_Y + 2.0)
                .width(104.0)
                .on_click(move || {
                    if !busy {
                        let mut a = asked.get_cloned();
                        a.toggle_pin = true;
                        asked.set(a);
                    }
                })
                .render(ctx);
        }
        if s.login_printer.is_none() && !s.pin_requested() && matches!(s.dest(), Dest::Saved(p) if p.tls && p.uuid.is_some()) {
            let asked = self.asked.clone();
            let busy = s.working.is_some();
            Button::secondary("Printer login…")
                .lead(phosphor::LOCK_SIMPLE)
                .icon_size(ICON_SIZE)
                .enabled(!busy)
                .at(RIGHT_X + 112.0, PIN_Y + 2.0)
                .width(156.0)
                .on_click(move || {
                    if !busy {
                        let mut a = asked.get_cloned();
                        a.open_login = true;
                        asked.set(a);
                    }
                })
                .render(ctx);
        }
        ctx.add(Node::Rect {
            rect: Rect::new(RIGHT_X, H - PAD - 32.0 - 8.0, RIGHT_W, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });
        let c = cancel_button();
        let asked = self.asked.clone();
        Button::secondary(if s.login_printer.is_some() { "Back" } else { "Cancel" })
            .at(c.x(), c.y())
            .width(c.w())
            .on_click(move || {
                let mut a = asked.get_cloned();
                a.cancel = true;
                asked.set(a);
            })
            .render(ctx);
        let p = print_button();
        let asked = self.asked.clone();
        let busy = s.working.is_some();
        Button::primary(s.button())
            .enabled(!busy)
            .at(p.x(), p.y())
            .width(p.w())
            .on_click(move || {
                if busy {
                    return;
                }
                let mut a = asked.get_cloned();
                a.print = Some(pergola::clipboard::current_activation());
                asked.set(a);
            })
            .render(ctx);
    }
}

/// A preview's sRGB pixels as a picture to draw.
pub fn picture(w: u32, h: u32, rgb: &[u8]) -> Option<Image> {
    if rgb.len() != (w * h * 3) as usize || w == 0 || h == 0 {
        return None;
    }
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for p in rgb.chunks_exact(3) {
        rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
    }
    Some(Image::new(w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::theme::Semantic;
    use pergola::{App, Event, Point};
    use prelum_ipp_codec::printer::PrinterState;
    use prelum_proto::print::{Nearby, Printer};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn app_with_dirty() -> (App<SheetView>, SheetView, Arc<AtomicBool>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let v = SheetView::new(Mutable::with_dirty(Sheet::new("Q4", false, None), dirty.clone()));
        let mut a = App::new_with_flag(v.clone(), dirty.clone());
        let _ = a.tick();
        (a, v, dirty)
    }

    fn app() -> (App<SheetView>, SheetView) {
        let (a, v, _) = app_with_dirty();
        (a, v)
    }

    fn sample_printer(id: u32, name: &str, with_uuid: bool) -> Printer {
        Printer {
            id,
            name: name.into(),
            uri: format!("ipps://10.0.0.{id}:631/ipp/print"),
            tls: true,
            fingerprint: None,
            uuid: with_uuid.then(|| format!("urn:uuid:00000000-0000-0000-0000-{id:012}")),
            make_and_model: String::new(),
            location: String::new(),
            network: "home".into(),
            elsewhere: false,
            state: Some(PrinterState::Idle),
            reasons: Vec::new(),
            markers: Vec::new(),
            media_supported: vec!["iso_a4_210x297mm".into(), "na_letter_8.5x11in".into()],
            media_default: Some("iso_a4_210x297mm".into()),
            duplex: true,
            color: true,
            new: false,
            changed: None,
            persona: String::new(),
            shared: false,
        }
    }

    fn sample_nearby(name: &str) -> Nearby {
        Nearby {
            uri: "ipp://10.0.0.9:631/ipp/print".into(),
            name: name.into(),
            make_and_model: String::new(),
            location: String::new(),
            announced: name.into(),
            tls: false,
            fingerprint: None,
            uuid: None,
            color: true,
            duplex: false,
            saved: None,
        }
    }

    fn click_point(a: &mut App<SheetView>, x: f32, y: f32) {
        let at = Point::new(x, y);
        a.handle_event(Event::PointerDown { at });
        a.handle_event(Event::PointerUp { at });
        let _ = a.tick();
    }

    fn click(a: &mut App<SheetView>, r: Rect) {
        click_point(a, r.x() + r.w() / 2.0, r.y() + r.h() / 2.0);
    }

    fn has_icon(tree: &pergola::node::NodeTree, ch: char) -> bool {
        let target = ch.to_string();
        tree.iter().any(|(_, n)| {
            matches!(n, Node::Text { content, style, .. } if style.family == font::ICONS && *content == target)
        })
    }

    fn assert_chrome_budgets(app: &App<SheetView>, label: &str) {
        let tree = app.tree();
        let ops = tree.len();
        assert!(ops < 600, "{label}: expected < 600 scene ops, got {ops}");

        let t = app.theme;
        let accent_fills = tree
            .iter()
            .filter(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_fill()))
            .count();
        assert_eq!(
            accent_fills, 1,
            "{label}: expected strictly 1 accent_fill CTA (Print/Save button), got {accent_fills}"
        );

        let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
        for (_, node) in tree.iter() {
            if let Node::Text { style, content, .. } = node {
                let sz_q = (style.size * 10.0).round() as i32;
                match style.family.as_str() {
                    font::ICONS => {
                        assert!(
                            matches!(sz_q, 140 | 160 | 200),
                            "{label}: ICONS {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    font::SANS => {
                        assert!(
                            matches!(sz_q, 110 | 130 | 150),
                            "{label}: SANS {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    font::MONO => {
                        assert_eq!(
                            sz_q, 130,
                            "{label}: MONO {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    other => panic!("{label}: unexpected font family {other:?}"),
                }
                pages.insert((style.family.clone(), sz_q));
            }
        }
        assert!(
            pages.len() <= 7,
            "{label}: exceeded 7 font atlas pages ({}): {pages:?}",
            pages.len()
        );
    }

    #[test]
    fn print_and_cancel_are_where_the_guard_is() {
        let (mut a, v) = app();
        click(&mut a, print_button());
        assert_eq!(v.asked.get_cloned().print, Some(None), "a press with no token (synthetic)");
        click(&mut a, cancel_button());
        assert!(v.asked.get_cloned().cancel);
    }

    #[test]
    fn a_row_chooses_its_printer_and_options_follow() {
        let (mut a, v) = app();
        // Only Save as PDF before the list: no copies row.
        assert!(!v.sheet.get_cloned().offers_copies());
        let mut s = v.sheet.get_cloned();
        s.set_nearby(vec![sample_nearby("Office")]);
        s.listed = true;
        v.sheet.set(s);
        let _ = a.tick();
        // The pointer rests on the row first (its hover drawn), then presses.
        let r = Rect::new(RIGHT_X, PAD + 34.0, RIGHT_W, ROW - 2.0);
        a.handle_event(Event::PointerMove { at: Point::new(r.x() + 20.0, r.y() + 10.0) });
        let _ = a.tick();
        click(&mut a, r);
        assert!(matches!(v.sheet.get_cloned().dest(), Dest::Nearby(_)));
        assert_eq!(v.sheet.get_cloned().button(), "Print");
    }

    #[test]
    fn pictures_from_previews() {
        let p = picture(2, 1, &[255, 0, 0, 0, 0, 255]).unwrap();
        assert_eq!(p.data().rgba, vec![255, 0, 0, 255, 0, 0, 255, 255]);
        assert!(picture(2, 2, &[0; 3]).is_none());
    }

    #[test]
    fn fixed_geometry_and_guard_invariants() {
        assert_eq!((W, H), (760.0, 540.0));
        assert_eq!(print_button(), Rect::new(620.0, 488.0, 120.0, 32.0));
        assert_eq!(pin_slot(), Rect::new(466.0, 422.0, 194.0, 36.0));
        assert_eq!(cancel_button(), Rect::new(504.0, 488.0, 104.0, 32.0));
    }

    #[test]
    fn app_mark_phosphor_icons_and_dirty_flag_wiring() {
        let (mut a, v, dirty) = app_with_dirty();
        assert!(!dirty.load(Ordering::Acquire), "tick clears dirty flag");

        let mut s = v.sheet.get_cloned();
        s.set_printers(vec![sample_printer(1, "Studio Laser", true)]);
        s.set_nearby(vec![sample_nearby("Hallway AirPrint")]);
        s.sheets = 4;
        s.showing = 2;
        v.sheet.set(s);
        assert!(dirty.load(Ordering::Acquire), "sheet.set flips shared dirty flag");
        assert!(!a.tick().is_empty(), "App re-renders immediately when dirty flag is set");
        assert!(!dirty.load(Ordering::Acquire), "tick clears dirty flag after re-render");

        // Header AppMark uses brand_bg + brand_border + brand_fg + PRINTER glyph.
        let t = a.theme;
        assert!(a.tree().iter().any(|(_, n)| matches!(n, Node::Rect { rect, fill, .. }
            if *fill == t.brand_bg()
                && (rect.x() - (RIGHT_X + stroke::DEFAULT)).abs() < 0.5
                && (rect.y() - (PAD + stroke::DEFAULT)).abs() < 0.5)));
        assert!(has_icon(a.tree(), phosphor::PRINTER), "AppMark + saved printer icon");
        assert!(has_icon(a.tree(), phosphor::BROADCAST), "nearby printer icon");
        assert!(has_icon(a.tree(), phosphor::FILE_PDF), "Save as PDF icon");
        assert!(has_icon(a.tree(), phosphor::CARET_LEFT), "preview previous icon");
        assert!(has_icon(a.tree(), phosphor::CARET_RIGHT), "preview next icon");
        assert!(has_icon(a.tree(), phosphor::KEY), "Use PIN icon");
        assert!(has_icon(a.tree(), phosphor::LOCK_SIMPLE), "Printer login icon");

        // Selected destination row uses accent_bg + accent_mark + accent_fg (never accent_fill).
        assert!(a.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_bg())));
        assert!(a.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_mark())));
        assert!(a.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, style, .. }
            if content == "Studio Laser" && style.color == t.accent_fg())));

        // Preview nav arrows step showing page cleanly via shared dirty flag.
        let nav_y = H - PAD - 32.0;
        click(&mut a, Rect::new(PAD + LEFT_W - NAV_BTN_W, nav_y, NAV_BTN_W, 32.0));
        assert_eq!(v.sheet.get_cloned().showing, 3);
        click(&mut a, Rect::new(PAD, nav_y, NAV_BTN_W, 32.0));
        assert_eq!(v.sheet.get_cloned().showing, 2);
    }

    #[test]
    fn copies_stepper_increments_decrements_and_clamps() {
        let (mut a, v, dirty) = app_with_dirty();
        let mut s = v.sheet.get_cloned();
        s.set_printers(vec![sample_printer(1, "Studio Laser", false)]);
        v.sheet.set(s);
        let _ = a.tick();

        // 2 destination rows (Saved + SavePdf) => copies row starts at PAD + 34 + 2*ROW + 24.
        let copies_y = PAD + 34.0 + 2.0 * ROW + 24.0;
        let stepper_x = RIGHT_X + LABEL_W;
        let stepper_cy = copies_y + 2.0 + 14.0;
        let minus_x = stepper_x + 10.0;
        let plus_x = stepper_x + STEPPER_W - 10.0;

        assert_eq!(v.sheet.get_cloned().copies, 1);
        assert!(has_icon(a.tree(), phosphor::MINUS));
        assert!(has_icon(a.tree(), phosphor::PLUS));

        // Clicking '-' at min (1) stays clamped at 1.
        click_point(&mut a, minus_x, stepper_cy);
        assert_eq!(v.sheet.get_cloned().copies, 1);

        // Clicking '+' increments to 2 and then 3 via shared dirty flag.
        click_point(&mut a, plus_x, stepper_cy);
        assert_eq!(v.sheet.get_cloned().copies, 2);
        click_point(&mut a, plus_x, stepper_cy);
        assert_eq!(v.sheet.get_cloned().copies, 3);

        // Clicking '-' decrements back to 2.
        click_point(&mut a, minus_x, stepper_cy);
        assert_eq!(v.sheet.get_cloned().copies, 2);

        // Clamp upper bound at MAX_COPIES.
        let mut s = v.sheet.get_cloned();
        s.copies = MAX_COPIES - 1;
        v.sheet.set(s);
        assert!(dirty.load(Ordering::Acquire));
        let _ = a.tick();
        click_point(&mut a, plus_x, stepper_cy);
        assert_eq!(v.sheet.get_cloned().copies, MAX_COPIES);
        click_point(&mut a, plus_x, stepper_cy);
        assert_eq!(v.sheet.get_cloned().copies, MAX_COPIES);
    }

    #[test]
    fn budgets_and_single_accent_fill_in_light_and_dark() {
        let (mut a, v) = app();
        let mut s = v.sheet.get_cloned();
        s.set_printers(vec![
            sample_printer(1, "Studio Laser", true),
            sample_printer(2, "Front Desk", true),
        ]);
        s.set_nearby(vec![sample_nearby("Guest Room")]);
        s.can_relayout = true;
        s.all_pages = false;
        s.sheets = 5;
        s.showing = 2;
        s.notice = Some(("Printer ready".into(), Tone::Quiet));
        v.sheet.set(s);

        for (mode, name) in [(Semantic::LIGHT, "Light"), (Semantic::DARK, "Dark")] {
            a.set_theme(mode);
            let _ = a.tick();
            assert_chrome_budgets(&a, &format!("normal-{name}"));
        }

        // Verify PIN sub-view and Login sub-view budgets + icons too.
        let mut s = v.sheet.get_cloned();
        s.pin_printer = Some(1);
        v.sheet.set(s);
        for (mode, name) in [(Semantic::LIGHT, "Light"), (Semantic::DARK, "Dark")] {
            a.set_theme(mode);
            let _ = a.tick();
            assert!(has_icon(a.tree(), phosphor::KEY));
            assert_chrome_budgets(&a, &format!("pin-{name}"));
        }

        let mut s = v.sheet.get_cloned();
        s.pin_printer = None;
        s.login_printer = Some(1);
        v.sheet.set(s);
        for (mode, name) in [(Semantic::LIGHT, "Light"), (Semantic::DARK, "Dark")] {
            a.set_theme(mode);
            let _ = a.tick();
            assert!(has_icon(a.tree(), phosphor::LOCK_SIMPLE));
            assert_chrome_budgets(&a, &format!("login-{name}"));
        }
    }

    fn rects_overlap(a: Rect, b: Rect) -> bool {
        a.w() > 0.0
            && a.h() > 0.0
            && b.w() > 0.0
            && b.h() > 0.0
            && a.x() < b.x() + b.w()
            && a.x() + a.w() > b.x()
            && a.y() < b.y() + b.h()
            && a.y() + a.h() > b.y()
    }

    fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
        let x0 = a.x().max(b.x());
        let y0 = a.y().max(b.y());
        let x1 = (a.x() + a.w()).min(b.x() + b.w());
        let y1 = (a.y() + a.h()).min(b.y() + b.h());
        (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
    }

    fn scroll_descendants(tree: &pergola::node::NodeTree, root: pergola::NodeId) -> Vec<pergola::NodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<pergola::NodeId> = tree.children_of(root).to_vec();
        while let Some(id) = stack.pop() {
            out.push(id);
            stack.extend(tree.children_of(id));
        }
        out
    }

    fn assert_options_never_overlap_bottom_chrome(
        app: &App<SheetView>,
        label: &str,
        expect_unclipped_fit: bool,
    ) -> (Rect, f32, f32) {
        let tree = app.tree();
        let (scroll_id, scroll_rect, offset, content_h) = tree
            .iter()
            .find_map(|(id, n)| match n {
                Node::Scroll { rect, offset, content_h, .. } => Some((id, *rect, *offset, *content_h)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label}: expected options ScrollView node"));

        let scroll_bottom = scroll_rect.y() + scroll_rect.h();
        assert!(
            scroll_bottom <= PIN_Y - 6.0,
            "{label}: options ScrollView bottom ({scroll_bottom}) must be <= PIN_Y - 6.0 ({})",
            PIN_Y - 6.0
        );

        let protected = [
            ("Use PIN", Rect::new(RIGHT_X, PIN_Y + 2.0, 104.0, 32.0)),
            ("Printer login", Rect::new(RIGHT_X + 112.0, PIN_Y + 2.0, 156.0, 32.0)),
            ("Cancel", cancel_button()),
            ("Print", print_button()),
        ];

        for (name, r) in protected {
            assert!(
                !rects_overlap(scroll_rect, r),
                "{label}: options ScrollView {scroll_rect:?} overlaps {name} {r:?}"
            );
        }

        if expect_unclipped_fit {
            assert!(
                content_h <= scroll_rect.h() + 0.5,
                "{label}: expected all option rows to fit unclipped (content_h={content_h}, viewport_h={})",
                scroll_rect.h()
            );
        }

        let kids = scroll_descendants(tree, scroll_id);
        assert!(!kids.is_empty(), "{label}: expected option widgets inside ScrollView");
        for id in kids {
            let Some(node) = tree.get(id) else { continue };
            if matches!(node, Node::Stack { .. }) {
                continue;
            }
            // Skip invisible focus-ring/halo placeholders (transparent rects).
            if matches!(node, Node::Rect { fill, .. } if fill.a == 0.0) {
                continue;
            }
            let r = node.rect();
            let shifted = Rect::new(r.x(), r.y() - offset, r.w(), r.h());
            if expect_unclipped_fit {
                assert!(
                    shifted.y() >= scroll_rect.y() - 0.5 && shifted.y() + shifted.h() <= PIN_Y - 6.0,
                    "{label}: unclipped option node {node:?} at {shifted:?} exceeds [{}, {}]",
                    scroll_rect.y(),
                    PIN_Y - 6.0
                );
                for (name, pr) in protected {
                    assert!(
                        !rects_overlap(shifted, pr),
                        "{label}: option node {node:?} ({shifted:?}) overlaps {name} ({pr:?})"
                    );
                }
            }
            if let Some(vis) = intersect_rect(shifted, scroll_rect) {
                assert!(
                    vis.y() + vis.h() <= PIN_Y - 6.0,
                    "{label}: visible clipped option rect {vis:?} exceeds PIN_Y - 6.0 ({})",
                    PIN_Y - 6.0
                );
                for (name, pr) in protected {
                    assert!(
                        !rects_overlap(vis, pr),
                        "{label}: visible option rect {vis:?} overlaps {name} ({pr:?})"
                    );
                }
            }
        }
        (scroll_rect, offset, content_h)
    }

    #[test]
    fn options_fit_without_overlap_and_scroll_cleanly_above_pin_bar() {
        let (mut a, v, dirty) = app_with_dirty();

        // Case 1: 2 saved TLS+UUID color+duplex printers + Save as PDF (3 rows),
        // can_relayout = true, Pages = All (all 8 option rows must fit unclipped).
        let mut s = v.sheet.get_cloned();
        s.can_relayout = true;
        s.all_pages = true;
        s.set_printers(vec![
            sample_printer(1, "Studio LaserJet Pro", true),
            sample_printer(2, "Hallway Mono", true),
        ]);
        v.sheet.set(s);
        let _ = a.tick();
        assert_chrome_budgets(&a, "3-dest-all-pages");

        let (scroll_r, _, content_h) =
            assert_options_never_overlap_bottom_chrome(&a, "3-dest-all-pages", true);
        assert!(content_h <= scroll_r.h(), "8 rows fit with room to spare: {content_h} <= {}", scroll_r.h());

        // Verify all 8 option row labels are rendered and the last row ("Fit to paper")
        // sits strictly above PIN_Y - 6.0 and is directly clickable without hitting Use PIN.
        for expected in ["Copies", "Pages", "Colour", "Two-sided", "Paper", "Orientation", "Per sheet", "Scale", "Fit to paper"] {
            assert!(
                a.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == expected)),
                "expected option label {expected:?} in tree"
            );
        }
        let fit_rect = a
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { rect, content, .. } if content == "Fit to paper" => Some(*rect),
                _ => None,
            })
            .expect("Fit to paper label");
        assert!(fit_rect.y() + fit_rect.h() <= PIN_Y - 6.0);
        click(&mut a, fit_rect);
        assert!(v.sheet.get_cloned().fit, "clicking Scale -> Fit to paper updates sheet");
        assert!(!v.asked.get_cloned().toggle_pin, "Scale click must not trigger Use PIN");

        // Clicking Use PIN works cleanly without hitting any option control.
        let use_pin = Rect::new(RIGHT_X, PIN_Y + 2.0, 104.0, 32.0);
        click(&mut a, use_pin);
        assert!(v.asked.get_cloned().toggle_pin);
        v.asked.set(Asked::default());

        // Case 2: Same 2 saved printers + Save as PDF, Pages = Some (9 rows -> scrolls cleanly).
        let mut s = v.sheet.get_cloned();
        s.all_pages = false;
        v.sheet.set(s);
        let _ = a.tick();
        assert_chrome_budgets(&a, "3-dest-some-pages");
        let (scroll_r, _, content_h) =
            assert_options_never_overlap_bottom_chrome(&a, "3-dest-some-pages", false);
        assert!(content_h > scroll_r.h(), "9 rows should engage ScrollView: {content_h} > {}", scroll_r.h());

        // Wheel-scrolling inside the options viewport advances scroll state via shared dirty flag.
        a.set_time(16.0);
        a.handle_event(Event::Scroll {
            at: Some(Point::new(scroll_r.x() + 40.0, scroll_r.y() + 40.0)),
            dx: 0.0,
            dy: 40.0,
            modifiers: pergola::Modifiers::default(),
            phase: pergola::event::ScrollPhase::None,
        });
        for step in 1..=30 {
            a.set_time(16.0 + step as f64 * 16.0);
            a.frame();
            let _ = a.tick();
        }
        assert!(v.scroll.get().physics.y > 0.0, "wheel scroll should advance options scroll offset");
        assert_options_never_overlap_bottom_chrome(&a, "3-dest-some-pages-scrolled", false);

        // Case 3: 4 saved TLS+UUID color+duplex printers + Save as PDF (MAX_ROWS = 5),
        // both Pages = All and Pages = Some.
        let mut s = v.sheet.get_cloned();
        s.all_pages = true;
        s.set_printers(vec![
            sample_printer(1, "Studio LaserJet Pro", true),
            sample_printer(2, "Hallway Mono", true),
            sample_printer(3, "Design Proofing", true),
            sample_printer(4, "Front Desk", true),
        ]);
        v.sheet.set(s);
        let _ = a.tick();
        assert_chrome_budgets(&a, "5-dest-all-pages");
        let (scroll_r, _, content_h) =
            assert_options_never_overlap_bottom_chrome(&a, "5-dest-all-pages", false);
        assert!(content_h > scroll_r.h(), "5 printers + 8 options must scroll cleanly");

        let mut s = v.sheet.get_cloned();
        s.all_pages = false;
        v.sheet.set(s);
        let _ = a.tick();
        assert_chrome_budgets(&a, "5-dest-some-pages");
        assert_options_never_overlap_bottom_chrome(&a, "5-dest-some-pages", false);

        // Clicking Printer login… under 5 printers + Pages = Some must hit the button,
        // never a clipped option row beneath PIN_Y.
        let printer_login = Rect::new(RIGHT_X + 112.0, PIN_Y + 2.0, 156.0, 32.0);
        click(&mut a, printer_login);
        assert!(v.asked.get_cloned().open_login, "Printer login button must remain clickable");

        // Returning to 2 printers + Pages = All clamps scroll offset back to 0 via shared dirty flag.
        let mut s = v.sheet.get_cloned();
        s.all_pages = true;
        s.set_printers(vec![
            sample_printer(1, "Studio LaserJet Pro", true),
            sample_printer(2, "Hallway Mono", true),
        ]);
        v.sheet.set(s);
        assert!(dirty.load(Ordering::Acquire));
        let _ = a.tick();
        let _ = a.tick();
        assert_eq!(v.scroll.get().physics.y, 0.0, "scroll offset clamps back to 0 when options fit");
        assert_options_never_overlap_bottom_chrome(&a, "3-dest-restored", true);
    }
}
