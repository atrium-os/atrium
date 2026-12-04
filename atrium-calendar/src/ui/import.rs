//! A picker grants one descriptor. Only an explicit press in Review can save.
use super::*;
use atrium_calendar::import::Candidates;
use atrium_chrome::truncate_to_width;
use pergola::{
    geom::Rect,
    node::{Node, TextStyle},
    theme::{font, space, stroke, type_size, Weight},
    widgets::phosphor,
};
use std::{fs::File, path::Path};
use uuid::Uuid;

#[cfg(target_os = "freebsd")]
use atrium_calendar::{
    import::{Outcome, Parse, Parsed, Prepared, FILE_LIMIT, FRAME_LIMIT},
    wire,
};
#[cfg(target_os = "freebsd")]
use limen::{
    picker::{Filter, ToChild, ToParent},
    proto::ParentEvent,
};
#[cfg(target_os = "freebsd")]
use pergola::embed::Embeds;
#[cfg(target_os = "freebsd")]
use sha2::{Digest, Sha256};
#[cfg(target_os = "freebsd")]
use std::{cell::RefCell, io::Read, rc::Rc};

const SLOT: u64 = 1;

#[derive(Clone)]
pub(super) enum Screen {
    MeetingChange(atrium_calendar::store::meeting_changes::ChangeDetail),
    Invitation(super::invitations::Sheet),
    InvitationProblem(String),
    ReplyPrepared,
    Picking,
    Reading,
    Problem(String),
    #[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
    Existing(NaiveDate),
    Ready {
        data: Arc<Candidates>,
        token: Uuid,
        revision: u64,
        offset: usize,
    },
}

#[cfg(target_os = "freebsd")]
pub(super) struct Picker {
    broker: Rc<RefCell<Embeds>>,
    id: u64,
    file: Option<File>,
    attach_deadline: Option<std::time::Instant>,
}

#[cfg(target_os = "freebsd")]
impl Picker {
    pub fn open(win: &mut Window, persona: &str) -> Result<Self, String> {
        let token = win.embed_token().ok_or("Calendar window is not ready")?;
        let broker = Embeds::connect().map_err(|_| "File picker unavailable")?;
        win.set_slot_binder(Embeds::binder(&broker));
        let id = broker
            .borrow_mut()
            .request("picker", token, SLOT)
            .map_err(|_| "Cannot open the file picker")?;
        let picker = Self {
            broker,
            id,
            file: None,
            attach_deadline: Some(std::time::Instant::now() + Duration::from_secs(10)),
        };
        let filter = Filter {
            extensions: vec!["ics".into()],
            title: "Choose a calendar file".into(),
            ..Filter::file()
        };
        picker
            .broker
            .borrow_mut()
            .send(
                id,
                ToChild::OpenInPersona {
                    filter,
                    persona: persona.into(),
                }
                .encode(),
            )
            .map_err(|_| "File picker disconnected")?;
        Ok(picker)
    }

    // None means still choosing, Ok(None) means the person cancelled.
    pub fn poll(&mut self) -> Option<Result<Option<File>, String>> {
        if self
            .attach_deadline
            .is_some_and(|due| std::time::Instant::now() >= due)
        {
            return Some(Err("Persona-aware file picker unavailable".into()));
        }
        let mut broker = self.broker.borrow_mut();
        let event = match broker.poll(Duration::from_millis(1)) {
            Ok(Some(e)) => e,
            Ok(None) => return None,
            Err(_) => return Some(Err("File picker disconnected".into())),
        };
        match event {
            ParentEvent::Attached { embed } if embed == self.id => {
                self.attach_deadline = None;
                None
            }
            ParentEvent::MessageFd { embed, bytes } => {
                let fd = broker.take_fd();
                if embed != self.id {
                    return None;
                }
                if let (
                    Some(ToParent::File {
                        write: false, size, ..
                    }),
                    Some(fd),
                ) = (ToParent::decode(&bytes), fd)
                {
                    if size > FILE_LIMIT as u64 {
                        return Some(Err("File exceeds the 4 MiB import limit".into()));
                    }
                    if self.file.is_none() {
                        self.file = Some(File::from(fd));
                        return None;
                    }
                }
                Some(Err("Expected one read-only calendar file".into()))
            }
            ParentEvent::Message { embed, bytes } if embed == self.id => {
                Some(match ToParent::decode(&bytes) {
                    Some(ToParent::Done { files: 1 }) => self
                        .file
                        .take()
                        .map(Some)
                        .ok_or("File picker returned no file".into()),
                    Some(ToParent::Cancelled) => Ok(None),
                    Some(ToParent::Failed { why })
                        if why == "Cannot verify the file picker persona" =>
                    {
                        Err(why)
                    }
                    _ => Err("File picker could not hand over the selection".into()),
                })
            }
            ParentEvent::ChildLost { embed } | ParentEvent::Detached { embed }
                if embed == self.id =>
            {
                Some(Err("File picker closed".into()))
            }
            _ => None,
        }
    }
}

#[cfg(target_os = "freebsd")]
impl Drop for Picker {
    fn drop(&mut self) {
        let _ = self.broker.borrow_mut().detach_embed(self.id);
    }
}

#[cfg(not(target_os = "freebsd"))]
pub(super) struct Picker;

#[cfg(not(target_os = "freebsd"))]
impl Picker {
    pub fn open(_win: &mut Window, _persona: &str) -> Result<Self, String> {
        Err("File picker is available on FreeBSD".into())
    }

    pub fn poll(&mut self) -> Option<Result<Option<File>, String>> {
        None
    }
}

#[cfg(target_os = "freebsd")]
pub(super) fn prepare(file: File, revision: u64, socket: &Path) -> Result<Screen, String> {
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= FILE_LIMIT as u64)
    {
        return Err("Choose a regular file up to 4 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read selected file")?;
    if bytes.len() > FILE_LIMIT {
        return Err("File exceeds the 4 MiB import limit".into());
    }
    let hash = Sha256::digest(&bytes).into();
    let fd = limen::fdpass::sealed_file("calendar-import", &bytes)
        .map_err(|_| "Could not seal the selected file")?;
    drop(bytes);
    let workers = atrium_worker::Workers::from_root(Path::new("/"), false)
        .map_err(|_| "Calendar format worker unavailable")?;
    let parsed: Parsed = workers
        .max_answer(FRAME_LIMIT + 16)
        .call("ical", &Parse { invitation: false }, Some(File::from(fd)))
        .map_err(|_| "Calendar format worker failed")?;
    let data: Candidates = match serde_json::from_slice(&parsed.schedule)
        .map_err(|_| "Invalid format worker reply")?
    {
        Outcome::Blocked(issue) => return Err(issue.message().into()),
        Outcome::Ready(c) => c,
        _ => return Err("Expected a local calendar file".into()),
    };
    if data.rows.is_empty()
        || data.rows.len() > atrium_calendar::import::ROW_LIMIT
        || data.rows.iter().any(|row| {
            row.source.is_some()
                || row.import_hash.is_some()
                || row.kind == Kind::Hold
                || !row.span.valid()
                || row.validate().is_err()
        })
    {
        return Err("Invalid normalized calendar schedule".into());
    }
    let prepared = wire::prepare_import(socket, revision, hash, data.rows.clone())?;
    Ok(match prepared {
        Prepared::New(token) => Screen::Ready {
            data: Arc::new(data),
            revision,
            token,
            offset: 0,
        },
        Prepared::Existing(date) => Screen::Existing(date),
    })
}

#[cfg(not(target_os = "freebsd"))]
pub(super) fn prepare(_file: File, _revision: u64, _socket: &Path) -> Result<Screen, String> {
    Err("Calendar import worker is available on FreeBSD".into())
}

impl Planner {
    pub(super) fn render_import(&self, ctx: &mut Ctx, screen: Screen, area: Rect) {
        let theme = ctx.theme;
        match &screen {
            Screen::MeetingChange(change) => {
                self.render_meeting_change(ctx, change, area);
                return;
            }
            Screen::Invitation(sheet) => {
                sheet.render(self, ctx, area);
                return;
            }
            Screen::InvitationProblem(reason) => {
                let card = centered_card_rect(area, 720.0);
                paint_card(ctx, card);
                let x0 = card.x() + space::LG;
                let y0 = card.y() + space::MD;
                paint_heading(ctx, x0, y0, phosphor::WARNING, "Invitation needs review");
                Label::new(reason.clone())
                    .at(x0, y0 + 36.0)
                    .size(type_size::SM)
                    .color(theme.text_secondary())
                    .render(ctx);
                self.control(
                    ctx,
                    Button::secondary("Back to calendar")
                        .lead(phosphor::ARROW_LEFT)
                        .icon_size(14.0),
                    x0,
                    card.y() + card.h() - 48.0,
                    156.0,
                    Action::CloseImport,
                );
                return;
            }
            Screen::ReplyPrepared => {
                let card = centered_card_rect(area, 720.0);
                paint_card(ctx, card);
                let x0 = card.x() + space::LG;
                let y0 = card.y() + space::MD;
                paint_heading(
                    ctx,
                    x0,
                    y0,
                    phosphor::CHECK_CIRCLE,
                    "Review your response in Mail",
                );
                Label::new("Send in Mail delivers the response to the organizer.")
                    .at(x0, y0 + 36.0)
                    .size(type_size::SM)
                    .color(theme.text_secondary())
                    .render(ctx);
                self.control(
                    ctx,
                    Button::secondary("Back to calendar")
                        .lead(phosphor::ARROW_LEFT)
                        .icon_size(14.0),
                    x0,
                    card.y() + card.h() - 48.0,
                    156.0,
                    Action::CloseImport,
                );
                return;
            }
            _ => {}
        }

        if matches!(screen, Screen::Picking) {
            let x0 = area.x() + space::LG;
            let y0 = area.y() + space::MD;
            paint_heading(ctx, x0, y0, phosphor::UPLOAD_SIMPLE, "Import calendar file");
            Label::new(format!(
                "Destination · {} — Choose an .ics file in Files.",
                self.calendar_name
            ))
            .at(x0, y0 + 30.0)
            .size(type_size::SM)
            .color(theme.text_secondary())
            .render(ctx);
            let node = ctx.add(Node::Rect {
                rect: area,
                fill: pergola::Color::TRANSPARENT,
                radius: 0.,
            });
            ctx.slot(node, SLOT);
            return;
        }

        let card = centered_card_rect(area, 740.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        paint_heading(ctx, x0, y, phosphor::UPLOAD_SIMPLE, "Import calendar file");
        y += 28.0;
        Label::new(format!("Destination · {}", self.calendar_name))
            .at(x0, y)
            .size(type_size::XS)
            .color(theme.text_secondary())
            .render(ctx);
        y += 28.0;

        let bottom_y = card.y() + card.h() - 48.0;
        match screen {
            Screen::MeetingChange(_)
            | Screen::Invitation(_)
            | Screen::InvitationProblem(_)
            | Screen::ReplyPrepared
            | Screen::Picking => unreachable!(),
            Screen::Reading => Label::new("Reading the selected file…")
                .at(x0, y)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx),
            Screen::Problem(why) => {
                Label::new("Import unavailable")
                    .at(x0, y)
                    .size(type_size::MD)
                    .weight(Weight::Semibold)
                    .color(theme.danger_fg())
                    .render(ctx);
                Label::new(why)
                    .at(x0, y + 28.0)
                    .size(type_size::SM)
                    .color(theme.text_secondary())
                    .render(ctx);
                self.control(
                    ctx,
                    Button::secondary("Back to calendar")
                        .lead(phosphor::ARROW_LEFT)
                        .icon_size(14.0),
                    x0,
                    bottom_y,
                    156.0,
                    Action::CloseImport,
                );
            }
            Screen::Existing(date) => {
                Label::new("This file already has a local copy.")
                    .at(x0, y)
                    .size(type_size::SM)
                    .render(ctx);
                self.control(
                    ctx,
                    Button::secondary("Back")
                        .lead(phosphor::ARROW_LEFT)
                        .icon_size(14.0),
                    x0,
                    bottom_y,
                    116.0,
                    Action::CloseImport,
                );
                self.control(
                    ctx,
                    Button::primary("Open existing day")
                        .lead(phosphor::CALENDAR_CHECK)
                        .icon_size(14.0),
                    x0 + 130.0,
                    bottom_y,
                    174.0,
                    Action::Browse(CalendarView::Today, date),
                );
            }
            Screen::Ready { data, offset, .. } => {
                let rows = &data.rows;
                let first = rows.iter().map(|e| e.date).min().unwrap();
                let last = rows.iter().map(|e| e.date).max().unwrap();
                Label::new(format!(
                    "{} events · Start dates {} – {}",
                    rows.len(),
                    first,
                    last
                ))
                .at(x0, y)
                .size(type_size::SM)
                .weight(Weight::Medium)
                .color(theme.accent_fg())
                .render(ctx);
                y += 28.0;

                let title_st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Medium,
                    color: theme.text_primary(),
                };
                for (i, e) in rows.iter().skip(offset).take(4).enumerate() {
                    let ry = y + i as f32 * 56.0;
                    let when = if e.kind == Kind::AllDay {
                        "All day".into()
                    } else {
                        format!(
                            "{}–{} · {}",
                            clock(e.span.start),
                            clock(e.span.end),
                            e.zone.map_or("Floating", |z| z.name.name())
                        )
                    };
                    let repeat = match e.kind {
                        Kind::Weekly => format!(" · Weekly ({} exceptions)", e.excluded.len()),
                        Kind::Occurrence { original, .. } => format!(" · Edited from {original}"),
                        _ => String::new(),
                    };
                    let disp = truncate_to_width(&e.title, &title_st, cw);
                    Label::new(disp)
                        .at(x0, ry)
                        .size(type_size::SM)
                        .weight(Weight::Medium)
                        .render(ctx);
                    Label::new(format!("{} · {when}{repeat}", e.date))
                        .at(x0, ry + 20.0)
                        .size(type_size::XS)
                        .color(theme.text_secondary())
                        .render(ctx);
                    rect(ctx, x0, ry + 44.0, cw, stroke::DEFAULT, theme.border_default());
                }

                let note_y = y + 232.0;
                if data.omitted_details {
                    Label::new(
                        "Only titles and schedules will be copied. Other file details are omitted.",
                    )
                    .at(x0, note_y)
                    .size(type_size::XS)
                    .color(theme.text_secondary())
                    .render(ctx);
                }

                let page_y = bottom_y - 42.0;
                if offset >= 4 {
                    self.control(
                        ctx,
                        Button::secondary("Previous")
                            .lead(phosphor::CARET_LEFT)
                            .icon_size(14.0),
                        x0,
                        page_y,
                        108.0,
                        Action::ImportPage(offset - 4),
                    );
                }
                if offset + 4 < rows.len() {
                    self.control(
                        ctx,
                        Button::secondary("Next")
                            .lead(phosphor::CARET_RIGHT)
                            .icon_size(14.0),
                        x0 + 120.0,
                        page_y,
                        108.0,
                        Action::ImportPage(offset + 4),
                    );
                }
                self.control(
                    ctx,
                    Button::secondary("Cancel"),
                    x0,
                    bottom_y,
                    112.0,
                    Action::CloseImport,
                );
                self.control(
                    ctx,
                    Button::primary("Save local copies")
                        .lead(phosphor::CHECK)
                        .icon_size(14.0),
                    x0 + cw - 186.0,
                    bottom_y,
                    186.0,
                    Action::SaveImport,
                );
            }
        }
    }
}
