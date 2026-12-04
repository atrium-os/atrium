//! Search fields and results belong to this window and are discarded on close.
use super::*;
use atrium_calendar::{SearchPage, SearchQuery, SEARCH_PAGE_SIZE};
use atrium_chrome::truncate_to_width;
use pergola::{
    geom::Rect,
    node::TextStyle,
    theme::{font, space, stroke, type_size, Weight},
    widgets::phosphor,
};

#[derive(Clone)]
pub(super) struct Results {
    pub query: SearchQuery,
    pub offset: usize,
    pub page: SearchPage,
}

#[derive(Clone)]
pub(super) struct SearchForm {
    text: Mutable<TextEdit>,
    start: Mutable<TextEdit>,
    end: Mutable<TextEdit>,
    pub results: Option<Results>,
}

impl SearchForm {
    pub fn new(planner: &Planner) -> Self {
        let mut dates = CalendarView::Month.dates(planner.shown.get());
        let first = dates.next().unwrap();
        let last = dates.last().unwrap_or(first);
        let field = |value: &str| planner.title.sibling(TextEdit::new(value));
        Self {
            text: field(""),
            start: field(&first.to_string()),
            end: field(&last.to_string()),
            results: None,
        }
    }

    fn query(&self) -> Result<SearchQuery, String> {
        let date = |field: &Mutable<TextEdit>| {
            field
                .get_cloned()
                .text()
                .trim()
                .parse::<NaiveDate>()
                .map_err(|_| "Enter both dates as YYYY-MM-DD".to_string())
        };
        Ok(SearchQuery {
            text: self.text.get_cloned().text().trim().to_owned(),
            start: date(&self.start)?,
            end: date(&self.end)?,
        })
    }

    pub fn request(&self, offset: Option<usize>) -> Result<Request, String> {
        let query = self.query()?;
        let revision = if offset.is_none() {
            None
        } else {
            Some(
                self.results
                    .as_ref()
                    .filter(|r| r.query == query)
                    .ok_or("Search again with these fields")?
                    .page
                    .revision,
            )
        };
        Ok(Request::Search {
            query,
            offset: offset.unwrap_or(0),
            revision,
        })
    }

    pub fn render(&self, planner: &Planner, ctx: &mut Ctx, area: Rect) {
        let theme = ctx.theme;
        let card = centered_card_rect(area, 780.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        planner.control(
            ctx,
            Button::secondary("Back to calendar")
                .lead(phosphor::ARROW_LEFT)
                .icon_size(14.0),
            x0,
            y,
            152.0,
            Action::SearchPanel(false),
        );
        paint_heading(ctx, x0 + 168.0, y + 6.0, phosphor::MAGNIFYING_GLASS, "Search events");
        y += 44.0;

        // Responsive search form bar
        let btn_w = 96.0;
        let date_w = 114.0;
        let gap = space::XS;
        let title_w = (cw - 2.0 * date_w - btn_w - 3.0 * gap).max(160.0);
        let fields = [
            ("Event title", &self.text, x0, title_w, 200u64),
            ("From", &self.start, x0 + title_w + gap, date_w, 201),
            (
                "Through",
                &self.end,
                x0 + title_w + date_w + 2.0 * gap,
                date_w,
                202,
            ),
        ];
        for (label, field, fx, width, key) in fields {
            Label::new(label)
                .at(fx, y)
                .size(type_size::XS)
                .weight(Weight::Medium)
                .color(theme.text_secondary())
                .render(ctx);
            let tx = planner.actions.clone();
            TextField::new(field.clone())
                .key(key)
                .autofocus(key == 200)
                .at(fx, y + 18.0)
                .width(width)
                .on_submit(move |_| {
                    let _ = tx.send(Action::Search(None));
                })
                .render(ctx);
        }
        planner.control(
            ctx,
            Button::primary("Search")
                .lead(phosphor::MAGNIFYING_GLASS)
                .icon_size(14.0),
            x0 + cw - btn_w,
            y + 18.0,
            btn_w,
            Action::Search(None),
        );
        y += 62.0;

        let Some(results) = self
            .results
            .as_ref()
            .filter(|r| self.query().as_ref() == Ok(&r.query))
        else {
            Label::new("Enter a title fragment and date range, then press Search or Enter.")
                .at(x0, y + space::XS)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
            return;
        };

        let Results { offset, page, .. } = results;
        if page.hits.is_empty() {
            Label::new("No matching titles in these dates")
                .at(x0, y + space::XS)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
            return;
        }

        Label::new(format!(
            "{}–{} of {}",
            offset + 1,
            offset + page.hits.len(),
            page.total
        ))
        .at(x0, y)
        .size(type_size::XS)
        .weight(Weight::Semibold)
        .color(theme.text_secondary())
        .render(ctx);
        y += 22.0;

        let open_w = 118.0;
        let max_text_w = (cw - open_w - space::MD).max(120.0);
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

        let row_step = 50.0;
        for (i, hit) in page.hits.iter().enumerate() {
            let ry = y + row_step * i as f32;
            let title = truncate_to_width(&hit.title, &title_st, max_text_w);
            Label::new(title)
                .at(x0, ry + 2.0)
                .size(type_size::SM)
                .weight(Weight::Medium)
                .render(ctx);

            let when = if hit.kind == Kind::AllDay {
                "All day".into()
            } else if let Some(source) = hit.source {
                source.clock_label()
            } else {
                format!("{}–{}", clock(hit.span.start), clock(hit.span.end))
            };
            let detail = match hit.kind {
                Kind::Occurrence { original, .. } if original != hit.date => {
                    format!(" · Moved from {original}")
                }
                Kind::Occurrence { .. } => " · Edited occurrence".into(),
                Kind::Weekly => " · Weekly".into(),
                Kind::Hold => " · Private hold".into(),
                _ => String::new(),
            };
            let basis = hit
                .source_zone
                .map(|z| format!(" {} · {z}", page.viewing_zone))
                .unwrap_or_default();
            let sub = truncate_to_width(
                &format!("{}  {when}{basis}{detail}", hit.date),
                &detail_st,
                max_text_w,
            );
            Label::new(sub)
                .at(x0, ry + 21.0)
                .size(type_size::XS)
                .color(theme.text_secondary())
                .render(ctx);

            planner.control(
                ctx,
                Button::secondary("Open in day")
                    .lead(phosphor::CALENDAR_CHECK)
                    .icon_size(14.0),
                x0 + cw - open_w,
                ry + 4.0,
                open_w,
                Action::OpenHit(hit.id, hit.date, page.revision),
            );
            rect(
                ctx,
                x0,
                ry + row_step - 4.0,
                cw,
                stroke::DEFAULT,
                theme.border_default(),
            );
        }

        let nav_y = (card.y() + card.h() - 44.0).max(y + row_step * page.hits.len() as f32 + 8.0);
        if *offset > 0 {
            planner.control(
                ctx,
                Button::secondary("Previous")
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                x0,
                nav_y,
                114.0,
                Action::Search(Some(offset.saturating_sub(SEARCH_PAGE_SIZE))),
            );
        }
        if offset + page.hits.len() < page.total {
            planner.control(
                ctx,
                Button::secondary("Next")
                    .lead(phosphor::CARET_RIGHT)
                    .icon_size(14.0),
                x0 + 126.0,
                nav_y,
                114.0,
                Action::Search(Some(offset + SEARCH_PAGE_SIZE)),
            );
        }
    }
}
