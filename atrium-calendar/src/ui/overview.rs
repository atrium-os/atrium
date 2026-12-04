//! Week and Month are date selectors over the same stored commitments as Today.
use super::*;
use atrium_chrome::truncate_to_width;
use pergola::{
    geom::Rect,
    node::{Node, TextStyle},
    theme::{font, radius, space, stroke, type_size, Weight},
    widgets::phosphor,
    Color,
};

pub(super) fn rect(ctx: &mut Ctx, x: f32, y: f32, w: f32, h: f32, fill: Color) {
    ctx.add(Node::Rect {
        rect: Rect::new(x, y, w, h),
        fill,
        radius: 0.,
    });
}

/// Renders a soft-accent selected day pill (`accent_bg` + `accent_fg` +
/// `1 px accent_mark` border) instead of solid `accent_fill` so the window
/// never exceeds the single `+ Event` primary CTA budget.
fn soft_selected_day_btn(
    ctx: &mut Ctx,
    r: Rect,
    label: String,
    actions: mpsc::Sender<Action>,
    action: Action,
) {
    let t = ctx.theme;
    let edge = ctx.add(Node::Rect {
        rect: r,
        fill: t.accent_mark(),
        radius: radius::SM,
    });
    let hov = ctx.is_hovered(edge);
    let prs = ctx.is_pressed(edge);
    let fill = if prs {
        t.state_pressed().over(t.accent_bg())
    } else if hov {
        t.state_hover().over(t.accent_bg())
    } else {
        t.accent_bg()
    };
    ctx.tree.insert(
        Some(edge),
        Node::Rect {
            rect: Rect::new(
                r.x() + stroke::DEFAULT,
                r.y() + stroke::DEFAULT,
                (r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                (r.h() - 2.0 * stroke::DEFAULT).max(1.0),
            ),
            fill,
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        },
    );
    let st = TextStyle {
        family: font::SANS.into(),
        size: type_size::SM,
        weight: Weight::Semibold,
        color: t.accent_fg(),
    };
    let m = Node::measure_text(&label, &st);
    ctx.tree.insert(
        Some(edge),
        Node::Text {
            rect: Rect::new(
                r.x() + (r.w() - m.w) * 0.5,
                r.y() + (r.h() - m.h) * 0.5,
                m.w,
                m.h,
            ),
            content: label,
            style: st,
        },
    );
    ctx.on_click(edge, move || {
        let _ = actions.send(action);
    });
    ctx.focusable(edge);
}

impl Planner {
    pub(super) fn overview(
        &self,
        ctx: &mut Ctx,
        shown: NaiveDate,
        data: &CalendarPage,
        area: Rect,
    ) {
        let view = data.view;
        let pad = if area.w() >= 900.0 {
            space::LG
        } else {
            space::MD
        };
        let x0 = area.x() + pad;
        let cw = (area.w() - 2.0 * pad).max(200.0);
        let top_y = area.y() + space::SM;

        // Responsive top toolbar: date jump on left, Prev / Next on right.
        let date_w = 122.0_f32.min((cw * 0.28).max(96.0));
        TextField::new(self.date.clone())
            .at(x0, top_y)
            .width(date_w)
            .render(ctx);
        let go_w = 88.0;
        self.control(
            ctx,
            Button::secondary("Go to date"),
            x0 + date_w + space::XS,
            top_y,
            go_w,
            Action::Load,
        );

        let nav_w = 96.0;
        let next_x = x0 + cw - nav_w;
        let prev_x = next_x - space::XS - nav_w;
        if prev_x >= x0 + date_w + space::XS + go_w + space::XS {
            if let Some(date) = view.adjacent(shown, false) {
                self.control(
                    ctx,
                    Button::secondary("Previous")
                        .lead(phosphor::CARET_LEFT)
                        .icon_size(14.0),
                    prev_x,
                    top_y,
                    nav_w,
                    Action::Browse(view, date),
                );
            }
            if let Some(date) = view.adjacent(shown, true) {
                self.control(
                    ctx,
                    Button::secondary("Next")
                        .lead(phosphor::CARET_RIGHT)
                        .icon_size(14.0),
                    next_x,
                    top_y,
                    nav_w,
                    Action::Browse(view, date),
                );
            }
        }

        let body = Rect::new(
            x0,
            top_y + 42.0,
            cw,
            (area.y() + area.h() - (top_y + 42.0) - space::SM).max(160.0),
        );
        if view == CalendarView::Week {
            self.week(ctx, shown, data, body);
        } else {
            self.month(ctx, shown, data, body);
        }
    }

    fn week(&self, ctx: &mut Ctx, shown: NaiveDate, data: &CalendarPage, body: Rect) {
        let theme = ctx.theme;
        let x0 = body.x();
        let cw = body.w();
        let day_col_w = 96.0;
        let timeline_w = (cw * 0.34).clamp(156.0, 340.0);
        let timeline_x = x0 + cw - timeline_w;
        let agenda_x = x0 + day_col_w + space::MD;
        let agenda_w = (timeline_x - space::MD - agenda_x).max(80.0);

        let hdr_y = body.y();
        Label::new("DAY")
            .at(x0, hdr_y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
        Label::new("AGENDA")
            .at(agenda_x, hdr_y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
        for (tx, label) in [
            (timeline_x, "00:00"),
            (timeline_x + timeline_w * 0.5 - 18.0, "12:00"),
            (timeline_x + timeline_w - 36.0, "24:00"),
        ] {
            Label::new(label)
                .at(tx, hdr_y)
                .size(type_size::XS)
                .color(theme.text_secondary())
                .render(ctx);
        }

        let rows_y = hdr_y + 22.0;
        let avail_h = (body.y() + body.h() - rows_y).max(336.0);
        let row_h = (avail_h / 7.0).clamp(48.0, 76.0);
        let btn_h = 32.0;

        let title_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: theme.text_primary(),
        };
        let detail_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: theme.text_secondary(),
        };

        for (i, date) in data.view.dates(shown).enumerate() {
            let y = rows_y + i as f32 * row_h;
            let btn_y = y + (row_h - 1.0 - btn_h) * 0.5;
            let label = date.format("%a %d").to_string();
            let action = Action::Browse(CalendarView::Today, date);

            if date == shown {
                soft_selected_day_btn(
                    ctx,
                    Rect::new(x0, btn_y, day_col_w, btn_h),
                    label,
                    self.actions.clone(),
                    action,
                );
            } else {
                self.control(
                    ctx,
                    Button::secondary(label).height(btn_h),
                    x0,
                    btn_y,
                    day_col_w,
                    action,
                );
            }

            let mut entries = data.on(date);
            if let Some(first) = entries.next() {
                let title_disp = truncate_to_width(&first.title, &title_st, agenda_w);
                Label::new(title_disp)
                    .at(agenda_x, y + (row_h * 0.5 - 16.0).max(4.0))
                    .size(type_size::SM)
                    .weight(Weight::Medium)
                    .color(theme.text_primary())
                    .render(ctx);

                let mut detail = if first.kind == Kind::AllDay {
                    "All day".into()
                } else if let Some(source) = first.source {
                    source.clock_label()
                } else {
                    format!("{}–{}", clock(first.span.start), clock(first.span.end))
                };
                let more = entries.count();
                if more > 0 {
                    detail.push_str(&format!(" · +{more} more"));
                }
                let levels = data.half_hours(date);
                if levels.contains(&2) {
                    detail.push_str(" · Overlap");
                }
                let detail_disp = truncate_to_width(&detail, &detail_st, agenda_w);
                Label::new(detail_disp)
                    .at(agenda_x, y + (row_h * 0.5 + 3.0).min(row_h - 16.0))
                    .size(type_size::XS)
                    .color(theme.text_secondary())
                    .render(ctx);

                // Base timeline track + run-length merged busy bars (keeps op count low!).
                let bar_y = y + (row_h - 1.0 - 8.0) * 0.5;
                ctx.add(Node::Rect {
                    rect: Rect::new(timeline_x, bar_y, timeline_w, 8.0),
                    fill: theme.bg_surface(),
                    radius: radius::XS,
                });
                let bin_w = timeline_w / 48.0;
                let mut slot = 0usize;
                while slot < 48 {
                    let level = levels[slot];
                    let start = slot;
                    while slot < 48 && levels[slot] == level {
                        slot += 1;
                    }
                    if level > 0 {
                        let fill = if level == 1 {
                            theme.accent_mark()
                        } else {
                            theme.warning_fg()
                        };
                        ctx.add(Node::Rect {
                            rect: Rect::new(
                                timeline_x + start as f32 * bin_w,
                                bar_y,
                                ((slot - start) as f32 * bin_w).max(2.0),
                                8.0,
                            ),
                            fill,
                            radius: 2.0,
                        });
                    }
                }
            } else {
                Label::new("Open")
                    .at(agenda_x, y + (row_h - 1.0 - 16.0) * 0.5)
                    .size(type_size::SM)
                    .color(theme.text_tertiary())
                    .render(ctx);
                ctx.add(Node::Rect {
                    rect: Rect::new(timeline_x, y + (row_h - 1.0 - 2.0) * 0.5, timeline_w, 2.0),
                    fill: theme.border_default(),
                    radius: 1.0,
                });
            }

            rect(
                ctx,
                x0,
                y + row_h - stroke::DEFAULT,
                cw,
                stroke::DEFAULT,
                theme.border_default(),
            );
        }
    }

    fn month(&self, ctx: &mut Ctx, shown: NaiveDate, data: &CalendarPage, body: Rect) {
        let theme = ctx.theme;
        let x0 = body.x();
        let cw = body.w();
        let gap = 6.0;
        let cell_w = ((cw - 6.0 * gap) / 7.0).max(56.0);

        let hdr_y = body.y();
        for (column, weekday) in ["MON", "TUE", "WED", "THU", "FRI", "SAT", "SUN"]
            .iter()
            .enumerate()
        {
            Label::new(*weekday)
                .at(x0 + column as f32 * (cell_w + gap) + space::XS, hdr_y)
                .size(type_size::XS)
                .weight(Weight::Semibold)
                .color(theme.text_secondary())
                .render(ctx);
        }

        let offset = shown.with_day(1).unwrap().weekday().num_days_from_monday() as usize;
        let dates: Vec<NaiveDate> = data.view.dates(shown).collect();
        let total_rows = (offset + dates.len()).div_ceil(7).max(5);
        let grid_y = hdr_y + 20.0;
        let avail_h = (body.y() + body.h() - grid_y).max(280.0);
        let cell_h = ((avail_h - (total_rows.saturating_sub(1) as f32) * gap)
            / total_rows as f32)
            .clamp(50.0, 96.0);

        let preview_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: theme.text_secondary(),
        };
        let count_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Medium,
            color: theme.accent_fg(),
        };

        for (i, date) in dates.into_iter().enumerate() {
            let slot = offset + i;
            let col = slot % 7;
            let row = slot / 7;
            let cx = x0 + col as f32 * (cell_w + gap);
            let cy = grid_y + row as f32 * (cell_h + gap);
            let cell_r = Rect::new(cx, cy, cell_w, cell_h);
            let selected = date == shown;

            let border_color = if selected {
                theme.accent_mark()
            } else {
                theme.border_default()
            };
            let hit = ctx.add(Node::Rect {
                rect: cell_r,
                fill: border_color,
                radius: radius::SM,
            });
            let hov = ctx.is_hovered(hit);
            let prs = ctx.is_pressed(hit);
            let base_fill = if selected {
                theme.accent_bg()
            } else {
                theme.bg_elevated()
            };
            let inner_fill = if prs {
                theme.state_pressed().over(base_fill)
            } else if hov {
                theme.state_hover().over(base_fill)
            } else {
                base_fill
            };
            ctx.tree.insert(
                Some(hit),
                Node::Rect {
                    rect: Rect::new(
                        cx + stroke::DEFAULT,
                        cy + stroke::DEFAULT,
                        (cell_w - 2.0 * stroke::DEFAULT).max(1.0),
                        (cell_h - 2.0 * stroke::DEFAULT).max(1.0),
                    ),
                    fill: inner_fill,
                    radius: (radius::SM - stroke::DEFAULT).max(0.0),
                },
            );

            // Day number (top-left of tile)
            let day_st = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: if selected {
                    Weight::Semibold
                } else {
                    Weight::Medium
                },
                color: if selected {
                    theme.accent_fg()
                } else {
                    theme.text_primary()
                },
            };
            let num = date.day().to_string();
            let nm = Node::measure_text(&num, &day_st);
            ctx.tree.insert(
                Some(hit),
                Node::Text {
                    rect: Rect::new(cx + space::XS, cy + 6.0, nm.w, nm.h),
                    content: num,
                    style: day_st,
                },
            );

            let entries: Vec<Entry> = data.on(date).collect();
            let count = entries.len();
            if count > 0 {
                let summary = if entries.iter().any(|e| e.kind == Kind::AllDay) {
                    if count == 1 {
                        "All day".into()
                    } else {
                        format!("All day · {count}")
                    }
                } else if count == 1 {
                    "1 event".into()
                } else {
                    format!("{count} events")
                };
                let max_tw = (cell_w - 2.0 * space::XS).max(20.0);
                let disp = truncate_to_width(&summary, &count_st, max_tw);
                let cm = Node::measure_text(&disp, &count_st);
                ctx.tree.insert(
                    Some(hit),
                    Node::Text {
                        rect: Rect::new(cx + space::XS, cy + 25.0, cm.w, cm.h),
                        content: disp,
                        style: count_st.clone(),
                    },
                );

                // Show first event title preview when cell is tall enough (e.g. 1280×720).
                if cell_h >= 68.0 {
                    let preview = truncate_to_width(&entries[0].title, &preview_st, max_tw);
                    let pm = Node::measure_text(&preview, &preview_st);
                    ctx.tree.insert(
                        Some(hit),
                        Node::Text {
                            rect: Rect::new(cx + space::XS, cy + 43.0, pm.w, pm.h),
                            content: preview,
                            style: preview_st.clone(),
                        },
                    );
                }
            }

            let tx = self.actions.clone();
            ctx.on_click(hit, move || {
                let _ = tx.send(Action::Browse(CalendarView::Today, date));
            });
            ctx.focusable(hit);
        }
    }
}
