//! Local changes use the revision and event selected from the agenda.
use super::*;
use atrium_calendar::{wire::EventChange, zone::alternatives, Fold, Zone};
use chrono::{LocalResult, Offset};
use chrono_tz::Tz;
use pergola::{
    geom::Rect,
    theme::{space, type_size, Weight},
    widgets::phosphor,
};
type FoldSelection = (Tz, NaiveDate, u16, Fold);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Form,
    ReviewChange,
    ReviewDelete,
}

#[derive(Clone)]
pub(super) struct Editor {
    creating: bool,
    zone: Option<Mutable<TextEdit>>,
    choices: [Option<FoldSelection>; 2],
    id: Uuid,
    revision: u64,
    shown: NaiveDate,
    scope: EditScope,
    kind: Kind,
    before: EventEdit,
    date: Mutable<TextEdit>,
    title: Mutable<TextEdit>,
    start: Mutable<TextEdit>,
    end: Mutable<TextEdit>,
    pub(super) stage: Stage,
}

impl Editor {
    fn endpoint(&self, end: bool) -> Result<(Tz, NaiveDate, u16), String> {
        let name = self
            .zone
            .as_ref()
            .ok_or("Missing source zone")?
            .get_cloned();
        let input = name.text().trim();
        let tz = atrium_calendar::zone::parse_name(input)
            .ok_or("Enter an IANA zone, such as America/New_York")?;
        let date = self
            .date
            .get_cloned()
            .text()
            .trim()
            .parse()
            .map_err(|_| "Enter a date as YYYY-MM-DD")?;
        Ok((
            tz,
            date,
            time(&if end {
                self.end.get_cloned()
            } else {
                self.start.get_cloned()
            })?,
        ))
    }

    pub(super) fn choose_fold(&mut self, end: bool, choice: Fold) {
        if let Ok((tz, date, minute)) = self.endpoint(end) {
            self.choices[usize::from(end)] = Some((tz, date, minute, choice));
        }
    }

    fn zone(&self) -> Result<Option<Zone>, String> {
        if self.zone.is_none() {
            return Ok(None);
        }
        let (name, date, start) = self.endpoint(false)?;
        let (_, _, end) = self.endpoint(true)?;
        let selected = |index: usize, minute| {
            self.choices[index]
                .filter(|(z, d, m, _)| (*z, *d, *m) == (name, date, minute))
                .map(|(_, _, _, c)| c)
        };
        Ok(Some(Zone {
            name,
            start_fold: selected(0, start),
            end_fold: selected(1, end),
        }))
    }

    pub(super) fn create(&self, kind: Kind) -> Result<Request, String> {
        if !self.creating || !matches!(kind, Kind::Appointment | Kind::Weekly) {
            return Err("Open the zoned event form first".into());
        }
        let f = self.draft()?;
        let entry = Entry {
            id: self.id,
            date: f.date,
            title: f.title,
            span: f.span,
            zone: f.zone,
            source: None,
            kind,
            import_hash: None,
            invitation: None,
            excluded: Vec::new(),
        };
        Ok(Request::Add {
            revision: self.revision,
            entry,
        })
    }

    pub(super) fn check_saved(&self) -> Result<(), String> {
        if self.draft()? != self.before {
            return Err("Save your edits before changing the reminder".into());
        }
        Ok(())
    }

    fn draft(&self) -> Result<EventEdit, String> {
        let fields = EventEdit {
            zone: self.zone()?,
            date: self
                .date
                .get_cloned()
                .text()
                .trim()
                .parse()
                .map_err(|_| "Enter a date as YYYY-MM-DD")?,
            title: self.title.get_cloned().text().trim().to_owned(),
            span: Span {
                start: time(&self.start.get_cloned())?,
                end: time(&self.end.get_cloned())?,
            },
        };
        Entry {
            id: self.id,
            date: fields.date,
            span: fields.span,
            title: fields.title.clone(),
            kind: self.kind,
            import_hash: None,
            invitation: None,
            excluded: Vec::new(),
            zone: fields.zone,
            source: None,
        }
        .validate()?;
        Ok(fields)
    }

    pub(super) fn request(&self, delete: bool) -> Result<Request, String> {
        if delete && self.stage != Stage::ReviewDelete
            || !delete && self.scope == EditScope::WholeSeries && self.stage != Stage::ReviewChange
        {
            return Err("Review the change first".into());
        }
        let replacement = if delete { None } else { Some(self.draft()?) };
        Ok(Request::Change {
            revision: self.revision,
            id: self.id,
            shown: self.shown,
            scope: self.scope,
            operation: replacement.map_or(EventChange::Delete, EventChange::Update),
        })
    }

    fn subject(&self) -> &'static str {
        match (self.scope, self.kind) {
            (EditScope::WholeSeries, _) => "whole weekly series",
            (_, Kind::Weekly | Kind::Occurrence { .. }) => "this occurrence",
            _ => "event",
        }
    }
}

impl Planner {
    pub(super) fn open_editor(&self, id: Uuid, scope: EditScope) -> Result<(), String> {
        let data = self.data.get_cloned().ok_or("Refresh the day first")?;
        let shown = self.shown.get();
        let selected = data
            .on(shown)
            .find(|e| e.id == id)
            .ok_or("Refresh the event first")?;
        let before = if scope == EditScope::WholeSeries {
            let series = selected.series_id().ok_or("Select a weekly series")?;
            data.entries
                .iter()
                .find(|e| e.id == series)
                .map(|e| {
                    let mut fields = e.fields_on(e.date);
                    if let Some(s) = e.source {
                        fields.date = s.first;
                    }
                    fields
                })
                .or_else(|| data.series.get(&series).cloned())
                .ok_or("Refresh the series first")?
        } else {
            selected.fields_on(shown)
        };
        self.begin_editor(
            id,
            data.revision,
            shown,
            scope,
            selected.kind,
            before,
            false,
        );
        Ok(())
    }

    pub(super) fn new_zoned(&self) -> Result<(), String> {
        let shown = self.shown.get();
        let revision = self
            .data
            .get_cloned()
            .ok_or("Refresh the calendar first")?
            .revision;
        let before = EventEdit {
            date: shown,
            title: self.title.get_cloned().text().to_owned(),
            span: Span {
                start: time(&self.start.get_cloned())?,
                end: time(&self.end.get_cloned())?,
            },
            zone: Some(Zone {
                name: self.viewing_zone(),
                start_fold: None,
                end_fold: None,
            }),
        };
        self.begin_editor(
            Uuid::new_v4(),
            revision,
            shown,
            EditScope::ThisEvent,
            Kind::Appointment,
            before,
            true,
        );
        Ok(())
    }

    fn begin_editor(
        &self,
        id: Uuid,
        revision: u64,
        shown: NaiveDate,
        scope: EditScope,
        kind: Kind,
        before: EventEdit,
        creating: bool,
    ) {
        let field = |value: &str| self.title.sibling(TextEdit::new(value));
        let choices = if let Some(z) = before.zone {
            [
                z.start_fold
                    .map(|f| (z.name, before.date, before.span.start, f)),
                z.end_fold
                    .map(|f| (z.name, before.date, before.span.end, f)),
            ]
        } else {
            [None, None]
        };
        self.editor.set(Some(Editor {
            id,
            revision,
            shown,
            scope,
            kind,
            creating,
            choices,
            zone: before.zone.map(|z| field(z.name.name())),
            date: field(&before.date.to_string()),
            title: field(&before.title),
            start: field(&clock(before.span.start)),
            end: field(&clock(before.span.end)),
            before,
            stage: Stage::Form,
        }));
        self.status.set(String::new());
    }

    pub(super) fn review(&self, stage: Stage) -> Result<(), String> {
        let mut edit = self.editor.get_cloned().ok_or("Open the event first")?;
        if stage == Stage::ReviewChange {
            edit.draft()?;
        }
        edit.stage = stage;
        self.editor.set(Some(edit));
        self.status.set(String::new());
        Ok(())
    }

    pub(super) fn render_editor(&self, ctx: &mut Ctx, edit: &Editor, area: Rect) {
        let theme = ctx.theme;
        let card = centered_card_rect(area, 720.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        self.control(
            ctx,
            Button::secondary("Cancel")
                .lead(phosphor::ARROW_LEFT)
                .icon_size(14.0),
            x0,
            y,
            108.0,
            Action::CloseEditor,
        );
        y += 42.0;

        let subject = edit.subject();
        let heading = match edit.stage {
            Stage::Form if edit.creating => "New zoned meeting".into(),
            Stage::Form => format!("Edit {subject}"),
            Stage::ReviewChange => "Review weekly series change".into(),
            Stage::ReviewDelete => format!("Delete {subject}?"),
        };
        let icon = match edit.stage {
            Stage::ReviewDelete => phosphor::TRASH_SIMPLE,
            Stage::ReviewChange => phosphor::REPEAT,
            Stage::Form if edit.zone.is_some() => phosphor::GLOBE,
            Stage::Form => phosphor::PENCIL_SIMPLE,
        };
        paint_heading(ctx, x0, y, icon, &heading);
        y += 30.0;

        let whole = edit.scope == EditScope::WholeSeries;
        if edit.stage != Stage::Form {
            let mut bottom = self.edit_summary(ctx, x0, y, "Currently", &edit.before);
            if edit.stage == Stage::ReviewChange {
                if let Ok(draft) = edit.draft() {
                    bottom = self.edit_summary(ctx, x0, bottom + space::SM, "Change to", &draft);
                }
            }
            let detail = match (edit.stage, whole) {
                (Stage::ReviewDelete, true) => {
                    "All occurrences, including individually moved meetings, will be removed."
                }
                (Stage::ReviewChange, true) => {
                    "Individually edited and skipped dates keep their exceptions."
                }
                (_, false)
                    if edit.kind == Kind::Weekly
                        || matches!(edit.kind, Kind::Occurrence { .. }) =>
                {
                    "The other occurrences keep their schedules."
                }
                _ => "This event will be removed from this calendar.",
            };
            let detail_y = bottom + space::SM;
            Label::new(detail)
                .at(x0, detail_y)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
            let delete = edit.stage == Stage::ReviewDelete;
            let btn_y = detail_y + 30.0;
            self.control(
                ctx,
                Button::secondary("Back to editor")
                    .lead(phosphor::ARROW_LEFT)
                    .icon_size(14.0),
                x0,
                btn_y,
                148.0,
                Action::Review(Stage::Form),
            );
            let confirm_btn = if delete {
                Button::destructive("Confirm deletion")
                    .lead(phosphor::TRASH_SIMPLE)
                    .icon_size(14.0)
            } else {
                Button::primary("Save series changes")
                    .lead(phosphor::CHECK)
                    .icon_size(14.0)
            };
            self.control(
                ctx,
                confirm_btn,
                x0 + 160.0,
                btn_y,
                190.0,
                Action::Change(delete),
            );
            return;
        }

        // Title field
        Label::new("Title")
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Medium)
            .color(theme.text_secondary())
            .render(ctx);
        TextField::new(edit.title.clone())
            .key(100)
            .autofocus(true)
            .at(x0, y + 18.0)
            .width(cw.min(520.0))
            .render(ctx);
        y += 62.0;

        // Date + Start + End + optional Source zone
        Label::new(if whole { "Series starts" } else { "Date" })
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Medium)
            .color(theme.text_secondary())
            .render(ctx);
        if whole {
            Label::new(edit.before.date.to_string())
                .mono()
                .at(x0, y + 24.0)
                .size(type_size::SM)
                .render(ctx);
        } else {
            TextField::new(edit.date.clone())
                .key(101)
                .at(x0, y + 18.0)
                .width(136.0)
                .render(ctx);
        }
        let mut fx = x0 + 148.0;
        if edit.kind == Kind::AllDay {
            Label::new("All day")
                .at(fx, y + 24.0)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
            fx += 88.0;
        } else {
            for (label, field, key) in [("Start", &edit.start, 102), ("End", &edit.end, 103)] {
                Label::new(label)
                    .at(fx, y)
                    .size(type_size::XS)
                    .weight(Weight::Medium)
                    .color(theme.text_secondary())
                    .render(ctx);
                TextField::new(field.clone())
                    .key(key)
                    .at(fx, y + 18.0)
                    .width(88.0)
                    .render(ctx);
                fx += 100.0;
            }
        }

        let button_y = if let Some(zone) = &edit.zone {
            let zone_w = (x0 + cw - fx).max(160.0);
            Label::new("Source time zone")
                .at(fx, y)
                .size(type_size::XS)
                .weight(Weight::Medium)
                .color(theme.text_secondary())
                .render(ctx);
            TextField::new(zone.clone())
                .key(104)
                .at(fx, y + 18.0)
                .width(zone_w)
                .render(ctx);
            let after_zone = self.render_zone(ctx, edit, x0, y + 66.0, cw);
            after_zone + space::MD
        } else {
            y + 68.0
        };

        if edit.creating {
            self.control(
                ctx,
                Button::primary("Save event")
                    .lead(phosphor::CALENDAR_PLUS)
                    .icon_size(14.0),
                x0,
                button_y,
                148.0,
                Action::CreateZoned(Kind::Appointment),
            );
            self.control(
                ctx,
                Button::secondary("Save weekly")
                    .lead(phosphor::REPEAT)
                    .icon_size(14.0),
                x0 + 160.0,
                button_y,
                148.0,
                Action::CreateZoned(Kind::Weekly),
            );
            return;
        }

        let action = if whole {
            Action::Review(Stage::ReviewChange)
        } else {
            Action::Change(false)
        };
        self.control(
            ctx,
            Button::primary(if whole {
                "Review changes…"
            } else {
                "Save changes"
            })
            .lead(phosphor::CHECK)
            .icon_size(14.0),
            x0,
            button_y,
            156.0,
            action,
        );
        self.control(
            ctx,
            Button::secondary("Delete…")
                .lead(phosphor::TRASH_SIMPLE)
                .icon_size(14.0),
            x0 + 168.0,
            button_y,
            122.0,
            Action::Review(Stage::ReviewDelete),
        );

        let rem_x = x0 + 302.0;
        let rem_w = (x0 + cw - rem_x).min(248.0);
        let series_id = match edit.kind {
            Kind::Weekly => Some(edit.id),
            Kind::Occurrence { series, .. } => Some(series),
            _ => None,
        };
        if whole {
            if let (Some(series_id), Some(page)) = (series_id, self.data.get_cloned()) {
                let series_enabled = page.series_reminder_enabled(series_id);
                let (btn_x, btn_y) = if rem_w >= 210.0 {
                    (rem_x, button_y)
                } else {
                    (x0, button_y + 42.0)
                };
                self.control(
                    ctx,
                    Button::secondary(if series_enabled {
                        "Turn series reminder off"
                    } else {
                        "Remind for whole series"
                    })
                    .lead(if series_enabled {
                        phosphor::BELL_SLASH
                    } else {
                        phosphor::BELL
                    })
                    .icon_size(14.0)
                    .active(series_enabled),
                    btn_x,
                    btn_y,
                    236.0,
                    Action::SetSeriesReminder {
                        revision: edit.revision,
                        id: series_id,
                        from_date: edit.shown,
                        enabled: !series_enabled,
                    },
                );
            }
        } else if matches!(
            edit.kind,
            Kind::Appointment | Kind::Weekly | Kind::Occurrence { .. }
        ) {
            if let Some(page) = self.data.get_cloned() {
                if let Some(row) = page.on(edit.shown).find(|r| r.id == edit.id) {
                    let slot = atrium_calendar::store::reminders::Slot::for_row(&row, edit.shown);
                    let enabled = page.reminder_enabled_for(slot);
                    let (btn_x, btn_y) = if rem_w >= 210.0 {
                        (rem_x, button_y)
                    } else {
                        (x0, button_y + 42.0)
                    };
                    self.control(
                        ctx,
                        Button::secondary(if enabled {
                            "Turn reminder off"
                        } else {
                            "Remind at saved start"
                        })
                        .lead(if enabled {
                            phosphor::BELL_SLASH
                        } else {
                            phosphor::BELL
                        })
                        .icon_size(14.0)
                        .active(enabled),
                        btn_x,
                        btn_y,
                        224.0,
                        Action::SetReminder {
                            revision: edit.revision,
                            id: edit.id,
                            shown: edit.shown,
                            enabled: !enabled,
                        },
                    );
                }
            }
        }
    }

    fn render_zone(&self, ctx: &mut Ctx, edit: &Editor, x0: f32, start_y: f32, cw: f32) -> f32 {
        let theme = ctx.theme;
        let mut y = start_y;
        for (end, label) in [(false, "Start"), (true, "End")] {
            let (name, date, minute) = match edit.endpoint(end) {
                Ok(p) => p,
                Err(e) => {
                    Label::new(e)
                        .at(x0, y)
                        .size(type_size::SM)
                        .color(theme.danger_fg())
                        .render(ctx);
                    return y + 26.0;
                }
            };
            match alternatives(name, date, minute) {
                LocalResult::None => {
                    Label::new(format!(
                        "{label} time does not exist on this date in {name}."
                    ))
                    .at(x0, y)
                    .size(type_size::SM)
                    .color(theme.danger_fg())
                    .render(ctx);
                    y += 26.0;
                }
                LocalResult::Single(at) => {
                    Label::new(format!(
                        "{label} · UTC{} · {}",
                        at.offset().fix(),
                        at.to_utc().format("%Y-%m-%d %H:%M UTC")
                    ))
                    .at(x0, y)
                    .size(type_size::SM)
                    .color(theme.text_secondary())
                    .render(ctx);
                    y += 24.0;
                }
                LocalResult::Ambiguous(first, second) => {
                    Label::new(format!("{label} repeats. Choose an offset:"))
                        .at(x0, y)
                        .size(type_size::SM)
                        .color(theme.warning_fg())
                        .render(ctx);
                    y += 22.0;
                    let fold_w = ((cw - space::XS) * 0.5).min(196.0);
                    for (idx, (fold, at)) in [(Fold::Earlier, first), (Fold::Later, second)]
                        .into_iter()
                        .enumerate()
                    {
                        let fold_label = format!(
                            "{} · UTC{}",
                            if fold == Fold::Earlier {
                                "First"
                            } else {
                                "Second"
                            },
                            at.offset().fix()
                        );
                        let is_sel =
                            edit.choices[usize::from(end)] == Some((name, date, minute, fold));
                        // Soft active state (accent_bg + accent_fg), never accent_fill!
                        self.control(
                            ctx,
                            Button::secondary(fold_label).active(is_sel),
                            x0 + idx as f32 * (fold_w + space::XS),
                            y,
                            fold_w,
                            Action::ChooseFold(end, fold),
                        );
                    }
                    y += 40.0;
                }
            }
        }
        if let Ok(f) = edit.draft() {
            if let Some(z) = f.zone {
                if let Ok((start, end)) = z.interval(f.date, f.span, false) {
                    Label::new(format!(
                        "Agenda · {} – {}",
                        start
                            .with_timezone(&self.viewing_zone())
                            .format("%b %d %H:%M %Z"),
                        end.with_timezone(&self.viewing_zone())
                            .format("%b %d %H:%M %Z")
                    ))
                    .at(x0, y + 6.0)
                    .size(type_size::SM)
                    .weight(Weight::Medium)
                    .color(theme.accent_fg())
                    .render(ctx);
                    y += 28.0;
                }
            }
        }
        y
    }

    fn edit_summary(&self, ctx: &mut Ctx, x0: f32, y: f32, label: &str, fields: &EventEdit) -> f32 {
        let theme = ctx.theme;
        Label::new(label.to_uppercase())
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
        let mut line_y = y + 20.0;
        let chars: Vec<_> = fields.title.chars().collect();
        for line in chars.chunks(56) {
            Label::new(line.iter().collect::<String>())
                .at(x0, line_y)
                .size(type_size::SM)
                .weight(Weight::Medium)
                .render(ctx);
            line_y += 18.0;
        }
        Label::new(format!(
            "{}  {}–{} {}",
            fields.date,
            clock(fields.span.start),
            clock(fields.span.end),
            fields.zone.map(|z| z.name.name()).unwrap_or("")
        ))
        .mono()
        .at(x0, line_y + 4.0)
        .size(type_size::SM)
        .color(theme.text_secondary())
        .render(ctx);
        if let Some(zone) = fields.zone {
            if let Ok((start, end)) = zone.interval(fields.date, fields.span, false) {
                line_y += 20.0;
                Label::new(format!(
                    "{} – {} UTC",
                    start.format("%b %d %H:%M"),
                    end.format("%b %d %H:%M")
                ))
                .at(x0, line_y + 4.0)
                .size(type_size::XS)
                .color(theme.text_secondary())
                .render(ctx);
            }
        }
        line_y + 28.0
    }
}
