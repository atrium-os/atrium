//! Installed revisions, security findings and update consent come from Opifex.
use crate::view::{button, card, em, icon, text, width, CuriaView, Look};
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
    widgets::{phosphor as ph, ScrollView},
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
    pub(crate) fn app_updates(&self, ctx: &mut Ctx, x: f32, w: f32, y0: f32, y_end: f32) {
        let t = ctx.theme;
        let state = self.updates.get_cloned();
        let mut y_hdr = y0 + em(18.0);
        text(
            ctx,
            x,
            y_hdr + em(12.0),
            "App updates",
            type_size::MD,
            Weight::Semibold,
            t.text_primary(),
        );
        y_hdr += em(32.0);
        let status = if !state.status.is_empty() {
            state.status.as_str()
        } else if state.busy {
            "Checking…"
        } else if state.rows.is_empty() {
            "No installed apps"
        } else {
            ""
        };
        if !status.is_empty() {
            text(
                ctx,
                x,
                y_hdr + em(10.0),
                status,
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
            y_hdr += em(26.0);
        }
        let page = self.updates.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let content = Draw(move |ctx: &mut Ctx| {
            let t = ctx.theme;
            let height: f32 = state
                .rows
                .iter()
                .map(|r| em(96.0 + 22.0 * r.notes.len() as f32))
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
            let mut y = em(2.0);
            for row in &state.rows {
                let rh = em(86.0 + 22.0 * row.notes.len() as f32);
                card(ctx, 0.0, y, w, rh);
                let glyph = if row.update.is_some() {
                    ph::CLOUD_ARROW_DOWN
                } else {
                    ph::PACKAGE
                };
                icon(
                    ctx,
                    em(16.0),
                    y + em(16.0),
                    glyph,
                    16.0,
                    if row.update.is_some() {
                        t.accent_fg()
                    } else {
                        t.text_secondary()
                    },
                );
                let mut cy = y + em(22.0);
                text(
                    ctx,
                    em(42.0),
                    cy,
                    &format!("{}  {}", row.id, row.version),
                    type_size::MD,
                    Weight::Semibold,
                    t.text_primary(),
                );
                if let Some(version) = &row.update {
                    let (p, id) = (page.clone(), row.id.clone());
                    let label = format!("Review {version}");
                    let bw = width(&label, type_size::SM, Weight::Medium) + em(24.0);
                    button(
                        ctx,
                        w - bw - em(14.0),
                        y + em(14.0),
                        &label,
                        Look::Secondary,
                        !state.busy,
                        move || {
                            let mut s = p.get_cloned();
                            s.review = Some(id.clone());
                            p.set(s);
                        },
                    );
                }
                cy += em(22.0);
                let publisher = if row.publisher.is_empty() {
                    "Unknown publisher"
                } else {
                    &row.publisher
                };
                text(
                    ctx,
                    em(42.0),
                    cy,
                    &format!("{} · {publisher}", row.source),
                    type_size::SM,
                    Weight::Regular,
                    t.text_secondary(),
                );
                cy += em(22.0);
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
                    em(42.0),
                    cy,
                    &checked,
                    type_size::XS,
                    Weight::Regular,
                    t.text_secondary(),
                );
                for note in &row.notes {
                    cy += em(22.0);
                    text(
                        ctx,
                        em(42.0),
                        cy,
                        note,
                        type_size::SM,
                        Weight::Regular,
                        t.text_primary(),
                    );
                }
                y += rh + em(10.0);
            }
            ctx.pop();
        });
        ScrollView::new(
            self.updates_scroll.clone(),
            Rect::new(x, y_hdr, w, (y_end - y_hdr - em(8.0)).max(0.0)),
            content,
        )
        .backdrop(t.bg_canvas())
        .emit(ctx);
    }
}
