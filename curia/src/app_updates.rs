//! Installed revisions, security findings and update consent come from Opifex.
use crate::view::{button, em, text, CuriaView, Look};
use opifex::{
    health::AppStatus,
    proto::{self, Request, Response},
};
use pergola::{
    geom::{Axis, Rect},
    layout::FlexStyle,
    node::Node,
    theme::{type_size, Weight},
    view::{Ctx, Draw},
    widgets::ScrollView,
};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Default)]
pub struct Page {
    pub rows: Vec<AppStatus>,
    pub status: String,
    pub review: Option<String>,
    pub busy: bool,
}

pub fn load() -> Result<Vec<AppStatus>, String> {
    let mut rows = Vec::new();
    let mut after = String::new();
    for _ in 0..256 {
        match proto::ask(&Request::AppUpdates {
            after: after.clone(),
        })? {
            Response::AppUpdates { rows: page } if page.len() <= 16 => {
                for row in &page {
                    if row.id <= after {
                        return Err("Invalid update page order".into());
                    }
                    after.clone_from(&row.id);
                }
                let done = page.len() < 16;
                rows.extend(page);
                if done {
                    rows.sort_by_key(|r| !r.attention);
                    return Ok(rows);
                }
            }
            Response::Error { message } => return Err(message),
            _ => return Err("Unexpected App updates response".into()),
        }
    }
    Err("App list exceeds the supported page limit".into())
}

pub fn review(id: &str) -> Result<String, String> {
    match opifex_sheet::install(id).map_err(|e| e.to_string())? {
        opifex_sheet::Answer::Installed => Ok("Update installed".into()),
        opifex_sheet::Answer::Declined => Ok("Update deferred".into()),
        opifex_sheet::Answer::Failed { why } => Err(why),
        _ => Err("Unexpected install sheet reply".into()),
    }
}

impl CuriaView {
    pub(crate) fn app_updates(&self, ctx: &mut Ctx, x: f32, w: f32, h: f32) {
        let t = ctx.theme;
        let state = self.updates.get_cloned();
        text(
            ctx,
            x,
            em(36.0),
            "App updates",
            type_size::XL,
            Weight::Semibold,
            t.text_primary(),
        );
        let status = if !state.status.is_empty() {
            state.status.as_str()
        } else if state.busy {
            "Checking…"
        } else if state.rows.is_empty() {
            "No installed apps"
        } else {
            ""
        };
        text(
            ctx,
            x,
            em(66.0),
            status,
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );
        let page = self.updates.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let content = Draw(move |ctx: &mut Ctx| {
            let height = state
                .rows
                .iter()
                .map(|r| em(82.0 + 22.0 * r.notes.len() as f32))
                .sum();
            let group = ctx.push(Node::stack(
                Axis::Vertical,
                Rect::new(0.0, 0.0, w, height),
                0.0,
            ));
            ctx.set_flex(
                group,
                FlexStyle {
                    free: true,
                    ..Default::default()
                },
            );
            let mut y = em(14.0);
            for row in &state.rows {
                text(
                    ctx,
                    0.0,
                    y,
                    &format!("{}  {}", row.id, row.version),
                    type_size::MD,
                    Weight::Semibold,
                    t.text_primary(),
                );
                if let Some(version) = &row.update {
                    let (p, id) = (page.clone(), row.id.clone());
                    button(
                        ctx,
                        w - em(138.0),
                        y - em(12.0),
                        &format!("Review {version}"),
                        Look::Secondary,
                        !state.busy,
                        move || {
                            let mut s = p.get_cloned();
                            s.review = Some(id.clone());
                            p.set(s);
                        },
                    );
                }
                y += em(22.0);
                let publisher = if row.publisher.is_empty() {
                    "Unknown publisher"
                } else {
                    &row.publisher
                };
                text(
                    ctx,
                    0.0,
                    y,
                    &format!("{} · {publisher}", row.source),
                    type_size::SM,
                    Weight::Regular,
                    t.text_secondary(),
                );
                y += em(22.0);
                let age = |time| {
                    if time == 0 {
                        "never".into()
                    } else {
                        format!("{} min ago", now.saturating_sub(time) / 60)
                    }
                };
                let checked = format!(
                    "Catalog checked {} · Security checked {}",
                    age(row.catalog_check),
                    age(row.last_check)
                );
                text(
                    ctx,
                    0.0,
                    y,
                    &checked,
                    type_size::SM,
                    Weight::Regular,
                    t.text_secondary(),
                );
                for note in &row.notes {
                    y += em(22.0);
                    text(
                        ctx,
                        0.0,
                        y,
                        note,
                        type_size::SM,
                        Weight::Regular,
                        t.text_primary(),
                    );
                }
                y += em(38.0);
            }
            ctx.pop();
        });
        ScrollView::new(
            self.updates_scroll.clone(),
            Rect::new(x, em(90.0), w, (h - em(98.0)).max(0.0)),
            content,
        )
        .backdrop(t.bg_canvas())
        .emit(ctx);
    }
}
