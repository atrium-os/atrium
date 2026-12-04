//! Mail receives one response choice on the channel for its selected part.
use super::*;
use atrium_calendar::{
    invitation::{Proposal, Review, SkipDecision, SkipEffect, SkipReview},
    wire,
};
use pergola::{
    geom::Rect,
    theme::{space, type_size, Weight},
    widgets::phosphor,
};
use portcullis_ipc::calendar::{self, Answer, Source};
use std::{os::unix::net::UnixStream, path::Path};

#[cfg(target_os = "freebsd")]
use atrium_calendar::import::{Outcome, Parse, Parsed, FILE_LIMIT, FRAME_LIMIT};
#[cfg(target_os = "freebsd")]
use std::{fs::File, os::fd::OwnedFd};

pub(super) struct Incoming {
    pub stream: UnixStream,
    pub source: Source,
    pub proposal: Proposal,
}
#[derive(Clone)]
pub(super) struct Sheet {
    source: Source,
    proposal: Proposal,
    review: Review,
    revision: u64,
    stream: Arc<UnixStream>,
    page: usize,
    choices: Vec<SkipDecision>,
    proposed_last: Option<NaiveDate>,
}

#[cfg(target_os = "freebsd")]
fn receive(file: File) -> Result<Incoming, String> {
    let mut stream = UnixStream::from(OwnedFd::from(file));
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|_| "Mail connection unavailable")?;
    let source: Source = calendar::read(&mut stream).map_err(|_| "Invalid Mail handoff")?;
    if !source.valid() {
        return Err("Invalid Mail account details".into());
    }
    let mut fds = portcullis_ipc::recv_fds(&stream, 1).map_err(|_| "Missing invitation part")?;
    let fd = fds.pop().ok_or("Missing invitation part")?;
    if !limen::fdpass::sealed(&fd) {
        return Err("Invitation part is not sealed".into());
    }
    let file = File::from(fd);
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= FILE_LIMIT as u64)
    {
        return Err("Invitation exceeds the file limit".into());
    }
    let workers = atrium_worker::Workers::from_root(Path::new("/"), false)
        .map_err(|_| "Invitation worker unavailable")?;
    let parsed: Parsed = workers
        .max_answer(FRAME_LIMIT + 16)
        .call("ical", &Parse { invitation: true }, Some(file))
        .map_err(|_| "Invitation worker failed")?;
    let proposal =
        match serde_json::from_slice(&parsed.schedule)
            .map_err(|_| "Invalid invitation worker response")?
        {
            Outcome::Invitation(p) => p,
            Outcome::Blocked(atrium_calendar::import::Issue::Recurrence) => return Err(
                "Calendar supports simple weekly requests and changes to one original occurrence."
                    .into(),
            ),
            Outcome::Blocked(i) => return Err(i.message().into()),
            _ => return Err("Expected a scheduling request".into()),
        };
    Ok(Incoming {
        source,
        proposal,
        stream,
    })
}

#[cfg(target_os = "freebsd")]
pub(super) fn listen() -> mpsc::Receiver<Result<Incoming, String>> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let Ok(Some(mut ch)) = atrium_open::Channel::connect() else {
            return;
        };
        while let Ok(Some(f)) = ch.recv(None) {
            if !f.write && f.mime == calendar::MIME && tx.send(receive(f.file)).is_err() {
                break;
            }
        }
    });
    rx
}

#[cfg(not(target_os = "freebsd"))]
pub(super) fn listen() -> mpsc::Receiver<Result<Incoming, String>> {
    let (_tx, rx) = mpsc::sync_channel(1);
    rx
}

impl Incoming {
    pub fn review(self, path: &Path, revision: u64) -> Result<Sheet, String> {
        let request = Request::ReviewInvitation {
            revision,
            source: self.source.clone(),
            proposal: self.proposal.clone(),
        };
        let review = wire::exchange(path, &request)?;
        let proposed_last = self
            .proposal
            .limit
            .zip(self.proposal.row.as_ref())
            .map(|(limit, row)| limit.last(row))
            .transpose()?;
        Ok(Sheet {
            proposed_last,
            source: self.source,
            proposal: self.proposal,
            stream: Arc::new(self.stream),
            page: 0,
            choices: vec![],
            review,
            revision,
        })
    }
}
fn schedule(row: &Entry) -> String {
    if row.kind == Kind::AllDay {
        return format!("{} · All day", row.date);
    }
    format!(
        "{} · {}–{} · {}",
        row.date,
        clock(row.span.start),
        clock(row.span.end),
        row.zone.map_or("Floating", |z| z.name.name())
    )
}
fn viewing_schedule(row: &Entry, view: chrono_tz::Tz) -> String {
    let Some(zone) = row.zone.filter(|z| z.name != view) else {
        return schedule(row);
    };
    let Ok((start, end)) = zone.interval(row.date, row.span, false) else {
        return schedule(row);
    };
    let start = start.with_timezone(&view);
    let end = end.with_timezone(&view);
    let end_format = if start.date_naive() == end.date_naive() {
        "%H:%M %:z"
    } else {
        "%Y-%m-%d %H:%M %:z"
    };
    format!(
        "{}–{} · {}",
        start.format("%Y-%m-%d · %H:%M %:z"),
        end.format(end_format),
        view
    )
}
impl Sheet {
    fn detail_count(&self) -> usize {
        self.proposal.exceptions.len()
            + self.proposal.cancelled_dates.len()
            + self.review.skips.len()
            + self.review.range_dates.len()
    }
    fn skip_page(&self) -> Option<&SkipReview> {
        let index = self.page.checked_sub(
            1 + self.proposal.exceptions.len() + self.proposal.cancelled_dates.len(),
        )?;
        self.review.skips.get(index)
    }
    fn choice_date(&self) -> Option<chrono::NaiveDate> {
        if self.review.reinstating {
            let day = self.review.range_dates.get(self.page.checked_sub(1)?)?;
            if self
                .review
                .cancelled_before_restart
                .as_ref()
                .is_some_and(|g| g.contains(day.original))
            {
                return None;
            }
            return day.private_copy.as_ref().map(|_| day.original);
        }
        self.skip_page()
            .filter(|s| s.effect == SkipEffect::ChooseLocalMove)
            .map(|s| s.original.date)
    }
    fn can_advance(&self) -> bool {
        self.choice_date()
            .is_none_or(|date| self.choices.iter().any(|c| c.original == date))
    }
    pub(super) fn choose_skip(&mut self, keep: bool) {
        let Some(original) = self.choice_date() else {
            return;
        };
        self.choices.retain(|c| c.original != original);
        self.choices.push(SkipDecision { original, keep });
    }
    pub(super) fn set_page(&mut self, page: usize) {
        if page <= self.detail_count()
            && page <= self.page + 1
            && (page <= self.page || self.can_advance())
        {
            self.page = page;
        }
    }

    fn reviewed_token(&self) -> Result<uuid::Uuid, String> {
        if self.page != self.detail_count() || !self.can_advance() {
            return Err("Review each affected date first.".into());
        }
        self.review
            .token
            .ok_or_else(|| "Review this proposal again".into())
    }
    pub fn save(&self) -> Result<Request, String> {
        Ok(Request::ApplyInvitation {
            choices: self.choices.clone(),
            revision: self.revision,
            token: self.reviewed_token()?,
        })
    }
    pub fn reply(&self, path: &Path, answer: Answer) -> Result<(), String> {
        let token = self.reviewed_token()?;
        let _: () = wire::exchange(
            path,
            &Request::CheckInvitation {
                revision: self.revision,
                token,
            },
        )?;
        if self.proposal.row.is_none() {
            return Err("A cancellation has no RSVP".into());
        }
        let reply = calendar::Reply {
            answer,
            scope: self.proposal.scope(),
            uid: self.proposal.uid.clone(),
            organizer: self.proposal.organizer.clone(),
            sequence: self.proposal.sequence,
            attendee: self.review.attendee.clone(),
        };
        calendar::write(
            &mut self.stream.try_clone().map_err(|_| "Mail disconnected")?,
            &reply,
        )
        .map_err(|_| "Reopen this invitation in Mail to respond".into())
    }
    pub fn render(&self, planner: &Planner, ctx: &mut Ctx, area: Rect) {
        let theme = ctx.theme;
        let card = centered_card_rect(area, 760.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        let p = &self.proposal;
        let heading = if self.review.reinstating && !p.this_and_future {
            "Review one returning meeting"
        } else if self.review.reinstating {
            "Review reinstatement"
        } else if p.row.is_none() {
            "Review cancellation"
        } else if self.review.previous.is_some() {
            "Review invitation change"
        } else {
            "Review invitation"
        };
        paint_heading(
            ctx,
            x0,
            y,
            if p.row.is_none() {
                phosphor::CALENDAR_X
            } else {
                phosphor::ENVELOPE_OPEN
            },
            heading,
        );
        y += 28.0;

        let title = p
            .row
            .as_ref()
            .or(self.review.previous.as_ref())
            .map_or("Meeting", |e| &e.title);
        Label::new(title)
            .at(x0, y)
            .size(type_size::MD)
            .weight(Weight::Medium)
            .render(ctx);
        y += 22.0;

        let grouped = !p.cancelled_dates.is_empty();
        let cancel_range = p.row.is_none() && p.this_and_future;
        let scope = if grouped {
            format!(
                "{} occurrences in this weekly series",
                p.cancelled_dates.len()
            )
        } else if let Some(o) = p.original {
            format!(
                "{} · originally {} {:02}:{:02} · {}",
                if p.this_and_future {
                    "This and future occurrences"
                } else {
                    "One occurrence"
                },
                o.date,
                o.minute / 60,
                o.minute % 60,
                o.zone.map_or("Floating", |z| z.name())
            )
        } else if self.review.weekly || p.weekly_cancellation {
            "Whole weekly series".into()
        } else if p.row.is_none() && self.review.previous.is_none() {
            "No matching saved meeting".into()
        } else {
            "One meeting".into()
        };
        let scope = if self.review.weekly && p.original.is_none() && !grouped {
            let prior_bound = self
                .review
                .previous
                .as_ref()
                .and_then(|e| e.invitation.as_ref())
                .and_then(|o| o.last);
            let visible_bound = if p.row.is_some() && p.limit.is_none() && prior_bound.is_some() {
                " · proposed with no end date".to_string()
            } else if p.row.is_some() {
                match p.limit.zip(self.proposed_last) {
                    Some((atrium_calendar::WeeklyLimit::Count(n), date)) => {
                        format!(" · {n} meetings · last {date}")
                    }
                    Some((_, date)) => format!(" · last regular meeting {date}"),
                    None => String::new(),
                }
            } else {
                self.review
                    .previous
                    .as_ref()
                    .and_then(|e| e.invitation.as_ref())
                    .and_then(|o| o.last)
                    .map_or_else(String::new, |d| format!(" · last regular meeting {d}"))
            };
            format!("{scope}{visible_bound}")
        } else {
            scope
        };
        Label::new(scope)
            .at(x0, y)
            .size(type_size::SM)
            .color(theme.accent_fg())
            .render(ctx);
        y += 24.0;

        let line = |ctx: &mut Ctx, y: f32, secondary: bool, s: String| {
            Label::new(s)
                .at(x0, y)
                .size(type_size::SM)
                .color(if secondary {
                    theme.text_secondary()
                } else {
                    theme.text_primary()
                })
                .render(ctx);
        };

        if self.page == 0 {
            line(ctx, y, true, format!("Mail sender · {}", self.source.from));
            y += 20.0;
            line(ctx, y, true, format!("Organizer · {}", p.organizer));
            y += 20.0;
            line(
                ctx,
                y,
                true,
                format!("Invited as · {}", self.review.attendee),
            );
            y += 26.0;

            if let Some(old) = self
                .review
                .previous
                .as_ref()
                .filter(|_| !grouped && !cancel_range)
            {
                line(
                    ctx,
                    y,
                    false,
                    format!(
                        "Current · {}",
                        viewing_schedule(old, planner.viewing_zone())
                    ),
                );
                y += 20.0;
                if let Some(o) = &old.invitation {
                    line(
                        ctx,
                        y,
                        true,
                        format!(
                            "Current place · {}",
                            if o.location.is_empty() {
                                "Unspecified"
                            } else {
                                &o.location
                            }
                        ),
                    );
                    y += 20.0;
                    if old.kind == Kind::Weekly
                        && p.original.is_none()
                        && p.row.is_some()
                        && (o.limit.is_some() || p.limit.is_some())
                    {
                        line(
                            ctx,
                            y,
                            true,
                            o.last.map_or_else(
                                || "Current series · no end date".into(),
                                |d| format!("Current series · last {d}"),
                            ),
                        );
                        y += 20.0;
                    }
                }
                y += 6.0;
            }
            if let Some(row) = &p.row {
                line(
                    ctx,
                    y,
                    false,
                    format!(
                        "Proposed · {}",
                        viewing_schedule(row, planner.viewing_zone())
                    ),
                );
                y += 20.0;
                line(
                    ctx,
                    y,
                    true,
                    format!(
                        "Proposed place · {}",
                        if p.location.is_empty() {
                            "Unspecified"
                        } else {
                            &p.location
                        }
                    ),
                );
                y += 22.0;
            } else {
                line(
                    ctx,
                    y,
                    false,
                    if cancel_range {
                        "Earlier original dates keep their saved times. Review local moves below."
                    } else if grouped {
                        "Review each date before removing these meetings."
                    } else if p.original.is_some() {
                        "Remove only this occurrence on this device."
                    } else if self.review.weekly {
                        "Remove the weekly series and its exceptions on this device."
                    } else {
                        "Remove this meeting on this device."
                    }
                    .into(),
                );
                y += 22.0;
            }
            if p.row.is_none()
                && p.original.is_some()
                && !cancel_range
                && !grouped
                && self.review.can_save
            {
                line(
                    ctx,
                    y,
                    true,
                    "Standalone private copies keep their saved times.".into(),
                );
                y += 20.0;
            }
            if let Some(summary) = &self.review.range_summary {
                line(ctx, y, true, summary.clone());
                y += 20.0;
            }
            if let Some(gap) = &self.review.cancelled_before_restart {
                line(
                    ctx,
                    y,
                    true,
                    format!(
                        "Original dates from {} until {} stay cancelled.",
                        gap.first, gap.restart
                    ),
                );
                y += 20.0;
            }
            if self.review.range_summary.is_none() && !self.review.skips.is_empty() {
                let restored = self
                    .review
                    .skips
                    .iter()
                    .filter(|s| s.effect == SkipEffect::Restore)
                    .count();
                let skipped = self.review.skips.len() - restored;
                line(
                    ctx,
                    y,
                    true,
                    format!("Skipped dates · {skipped}  ·  Reinstated dates · {restored}"),
                );
                y += 20.0;
            }
            if let Some(base) = self.review.previous.as_ref().filter(|e| {
                !grouped
                    && self.review.range_summary.is_none()
                    && self.review.skips.is_empty()
                    && e.kind == Kind::Weekly
                    && p.original.is_none()
                    && !e.excluded.is_empty()
            }) {
                let verb = if p.row.is_none() {
                    "removed"
                } else {
                    "preserved"
                };
                line(
                    ctx,
                    y,
                    true,
                    format!(
                        "Dates with saved exceptions {} · {}",
                        verb,
                        base.excluded
                            .iter()
                            .filter(|d| !p.exceptions.iter().any(|m| m.original.date == **d))
                            .count()
                    ),
                );
                y += 20.0;
            }
        } else if self.page > self.detail_count() - self.review.range_dates.len() {
            let date = &self.review.range_dates
                [self.page - 1 - (self.detail_count() - self.review.range_dates.len())];
            Label::new(if self.review.reinstating && !p.this_and_future {
                format!("Original occurrence · {}", date.original)
            } else {
                format!(
                    "Range date {} of {} · {}",
                    self.page,
                    self.detail_count(),
                    date.original
                )
            })
            .at(x0, y)
            .size(type_size::MD)
            .weight(Weight::Semibold)
            .render(ctx);
            y += 26.0;
            let display = |e: &atrium_calendar::EventEdit| {
                format!(
                    "{} · {}–{} · {}",
                    e.date,
                    clock(e.span.start),
                    clock(e.span.end),
                    e.zone.map_or("Floating", |z| z.name.name())
                )
            };
            let stays_cancelled = self
                .review
                .cancelled_before_restart
                .as_ref()
                .is_some_and(|gap| gap.contains(date.original));
            if let Some(copy) = &date.private_copy {
                line(ctx, y, false, format!("Your private copy · {}", display(copy)));
                y += 22.0;
            }
            if let Some(before) = &date.before {
                line(ctx, y, false, format!("Saved here · {}", display(before)));
                y += 22.0;
            }
            if let Some(after) = &date.after {
                line(
                    ctx,
                    y,
                    false,
                    format!(
                        "{} · {}",
                        if self.review.reinstating {
                            "Returns"
                        } else {
                            "Proposed"
                        },
                        display(after)
                    ),
                );
            } else {
                line(
                    ctx,
                    y,
                    true,
                    if stays_cancelled {
                        "This original meeting stays cancelled."
                    } else if date.before.is_some() {
                        "Keep the separately edited meeting."
                    } else {
                        "This date stays absent."
                    }
                    .into(),
                );
            }
            y += 24.0;
            if stays_cancelled && date.private_copy.is_some() {
                line(ctx, y, true, "Your private copy stays at its saved time.".into());
                y += 22.0;
            } else if date.private_copy.is_some() {
                line(ctx, y, true, "Only you see this choice.".into());
                y += 22.0;
                let picked = self.choices.iter().find(|c| c.original == date.original);
                planner.control(
                    ctx,
                    Button::secondary("Keep private copy").active(picked.is_some_and(|c| c.keep)),
                    x0,
                    y,
                    170.0,
                    Action::ChooseSkip(true),
                );
                planner.control(
                    ctx,
                    Button::secondary("Remove private copy")
                        .active(picked.is_some_and(|c| !c.keep)),
                    x0 + 182.0,
                    y,
                    170.0,
                    Action::ChooseSkip(false),
                );
                y += 40.0;
                if let Some(c) = picked {
                    line(
                        ctx,
                        y,
                        true,
                        if c.keep {
                            "Selected · keep private copy"
                        } else {
                            "Selected · remove private copy"
                        }
                        .into(),
                    );
                    y += 20.0;
                }
            }
            planner.control(
                ctx,
                Button::secondary("Previous")
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                x0,
                y + 6.0,
                130.0,
                Action::InvitationPage(self.page - 1),
            );
            y += 44.0;
        } else if let Some(skip) = self.skip_page() {
            let is_restore = skip.effect == SkipEffect::Restore;
            let skip_heading = if cancel_range {
                "Cancellation review"
            } else if is_restore {
                "Reinstated date"
            } else {
                "Skipped date"
            };
            Label::new(format!(
                "{skip_heading} · {} of {}",
                self.page,
                self.detail_count()
            ))
            .at(x0, y)
            .size(type_size::MD)
            .weight(Weight::Semibold)
            .render(ctx);
            y += 26.0;

            let original = skip.original;
            line(
                ctx,
                y,
                false,
                format!(
                    "Original slot · {} {} · {}",
                    original.date,
                    clock(original.minute),
                    original.zone.map_or("Floating", |z| z.name())
                ),
            );
            y += 22.0;
            if let Some(row) = &skip.current {
                line(
                    ctx,
                    y,
                    false,
                    format!(
                        "Saved here · {}",
                        viewing_schedule(row, planner.viewing_zone())
                    ),
                );
                y += 22.0;
            } else if is_restore {
                if let Some(mut row) = p.row.clone() {
                    row.date = original.date;
                    line(
                        ctx,
                        y,
                        false,
                        format!(
                            "Proposed · {}",
                            viewing_schedule(&row, planner.viewing_zone())
                        ),
                    );
                    y += 22.0;
                }
            }
            let note = match skip.effect {
                SkipEffect::Cancel => "Applying the cancellation removes this meeting.",
                SkipEffect::KeepEarlier => {
                    "Its original date is earlier. This saved meeting stays put."
                }
                SkipEffect::ChooseLocalMove if cancel_range => {
                    "You moved this meeting. Keep a private copy or remove it here."
                }
                SkipEffect::Skip => "Saving the series skips this meeting.",
                SkipEffect::AlreadyAbsent => "This date is already absent from your calendar.",
                SkipEffect::Restore => "Saving the series restores this regular meeting.",
                SkipEffect::KeepLocalMove => "Your saved local move stays in this calendar.",
                SkipEffect::ChooseLocalMove => {
                    "You edited this occurrence locally. Choose what to keep here."
                }
            };
            line(ctx, y, true, note.into());
            y += 24.0;
            if skip.effect == SkipEffect::ChooseLocalMove {
                let picked = self.choices.iter().find(|c| c.original == original.date);
                planner.control(
                    ctx,
                    Button::secondary(if cancel_range {
                        "Keep private copy"
                    } else {
                        "Keep my move"
                    })
                    .active(picked.is_some_and(|c| c.keep)),
                    x0,
                    y,
                    170.0,
                    Action::ChooseSkip(true),
                );
                planner.control(
                    ctx,
                    Button::secondary(if cancel_range {
                        "Remove it here"
                    } else {
                        "Skip it here"
                    })
                    .active(picked.is_some_and(|c| !c.keep)),
                    x0 + 182.0,
                    y,
                    170.0,
                    Action::ChooseSkip(false),
                );
                y += 40.0;
                if let Some(c) = picked {
                    line(
                        ctx,
                        y,
                        true,
                        if cancel_range && c.keep {
                            "Selected · keep private copy"
                        } else if cancel_range {
                            "Selected · remove it here"
                        } else if c.keep {
                            "Selected · keep my move"
                        } else {
                            "Selected · skip it here"
                        }
                        .into(),
                    );
                    y += 20.0;
                }
            }
            planner.control(
                ctx,
                Button::secondary("Previous")
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                x0,
                y + 6.0,
                130.0,
                Action::InvitationPage(self.page - 1),
            );
            y += 44.0;
        } else {
            let index = self.page - 1;
            let saved = self
                .review
                .previous_dates
                .get(index)
                .and_then(Option::as_ref);
            let (original, step_heading, entry, place) = if grouped {
                (
                    p.cancelled_dates[index].original,
                    "Cancellation",
                    saved,
                    saved
                        .and_then(|e| e.invitation.as_ref())
                        .map(|o| o.location.as_str()),
                )
            } else {
                let m = &p.exceptions[index];
                (
                    m.original,
                    "Included move",
                    Some(&m.row),
                    Some(m.location.as_str()),
                )
            };
            Label::new(format!(
                "{step_heading} {} of {}",
                self.page,
                self.detail_count()
            ))
            .at(x0, y)
            .size(type_size::MD)
            .weight(Weight::Semibold)
            .render(ctx);
            y += 26.0;
            if let Some(e) = entry {
                line(ctx, y, false, e.title.clone());
                y += 22.0;
            }
            line(
                ctx,
                y,
                true,
                format!(
                    "Originally · {} {} · {}",
                    original.date,
                    clock(original.minute),
                    original.zone.map_or("Floating", |z| z.name())
                ),
            );
            y += 22.0;
            if let Some(e) = saved {
                line(
                    ctx,
                    y,
                    false,
                    format!("Current · {}", viewing_schedule(e, planner.viewing_zone())),
                );
                y += 22.0;
            }
            if grouped {
                if self.review.can_save {
                    line(
                        ctx,
                        y,
                        true,
                        "Remove this saved occurrence with the other reviewed dates.".into(),
                    );
                    y += 22.0;
                }
            } else {
                line(
                    ctx,
                    y,
                    false,
                    format!(
                        "Proposed · {}",
                        viewing_schedule(&p.exceptions[index].row, planner.viewing_zone())
                    ),
                );
                y += 22.0;
            }
            if let Some(place) = place {
                line(
                    ctx,
                    y,
                    true,
                    format!(
                        "Place · {}",
                        if place.is_empty() {
                            "Unspecified"
                        } else {
                            place
                        }
                    ),
                );
                y += 22.0;
            }
            planner.control(
                ctx,
                Button::secondary("Previous")
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                x0,
                y + 6.0,
                130.0,
                Action::InvitationPage(self.page - 1),
            );
            y += 44.0;
        }

        if !self.review.notice.is_empty() {
            line(ctx, y + 4.0, true, self.review.notice.clone());
            y += 24.0;
        }

        if self.page < self.detail_count() && self.can_advance() {
            let label = if self.page == 0 {
                if self.detail_count() == 1 && self.review.range_summary.is_some() {
                    "Review date".into()
                } else if grouped
                    || p.this_and_future
                    || self.review.range_summary.is_some()
                    || !self.review.skips.is_empty()
                {
                    format!("Review {} dates", self.detail_count())
                } else {
                    format!("Review {} included moves", p.exceptions.len())
                }
            } else if grouped
                || self.review.range_summary.is_some()
                || p.this_and_future
                || !self.review.skips.is_empty()
            {
                "Next date".into()
            } else {
                "Next move".into()
            };
            planner.control(
                ctx,
                Button::secondary(label)
                    .lead(phosphor::CARET_RIGHT)
                    .icon_size(14.0),
                x0,
                y + 4.0,
                210.0,
                Action::InvitationPage(self.page + 1),
            );
            y += 42.0;
        }

        let bottom_y = (card.y() + card.h() - 46.0).max(y + 12.0);
        if self.page == self.detail_count()
            && self.can_advance()
            && self.review.token.is_some()
            && p.row.is_some()
        {
            let rsvp_y = (bottom_y - 68.0).max(y + 6.0);
            line(
                ctx,
                rsvp_y,
                true,
                if p.this_and_future {
                    "Your response covers this and future occurrences. Review it in Mail."
                } else if p.exceptions.is_empty() && self.review.skips.is_empty() {
                    "Choose a response to review in Mail before sending."
                } else {
                    "Your response applies to the whole series. Review it in Mail before sending."
                }
                .into(),
            );
            for (i, (label, answer)) in [
                ("Accept…", Answer::Accept),
                ("Maybe…", Answer::Maybe),
                ("Decline…", Answer::Decline),
            ]
            .into_iter()
            .enumerate()
            {
                planner.control(
                    ctx,
                    Button::secondary(label),
                    x0 + i as f32 * 124.0,
                    rsvp_y + 22.0,
                    114.0,
                    Action::ReplyInvitation(answer),
                );
            }
        }

        planner.control(
            ctx,
            Button::secondary("Back to calendar")
                .lead(phosphor::ARROW_LEFT)
                .icon_size(14.0),
            x0,
            bottom_y,
            152.0,
            Action::CloseImport,
        );
        if self.page == self.detail_count()
            && self.can_advance()
            && self.review.token.is_some()
            && self.review.can_save
        {
            let save_label = if p.row.is_none() {
                if cancel_range {
                    "Apply range cancellation"
                } else if grouped {
                    "Remove reviewed dates"
                } else if p.original.is_some() {
                    "Remove this occurrence"
                } else if self.review.weekly {
                    "Remove whole series"
                } else {
                    "Remove meeting"
                }
            } else if self.review.reinstating && !p.this_and_future {
                "Restore this meeting"
            } else if self.review.reinstating {
                "Restore reviewed dates"
            } else if p.this_and_future {
                "Apply reviewed range"
            } else if self.review.weekly && p.original.is_none() {
                "Save whole series"
            } else if p.original.is_some() {
                "Apply to this occurrence"
            } else if self.review.previous.is_some() {
                "Apply change on device"
            } else {
                "Add to this calendar"
            };
            let btn = if p.row.is_none() {
                Button::destructive(save_label)
            } else {
                Button::primary(save_label)
            };
            let bw = 224.0;
            planner.control(
                ctx,
                btn,
                x0 + cw - bw,
                bottom_y,
                bw,
                Action::ApplyInvitation {
                    cancellation: p.row.is_none(),
                },
            );
        }
    }
}

impl Planner {
    pub(super) fn render_meeting_change(
        &self,
        ctx: &mut Ctx,
        change: &atrium_calendar::store::meeting_changes::ChangeDetail,
        area: Rect,
    ) {
        let theme = ctx.theme;
        let card = centered_card_rect(area, 740.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        let when = |edit: &EventEdit| {
            if change.all_day {
                format!("{} · All day", edit.date)
            } else {
                format!(
                    "{} · {}–{} · {}",
                    edit.date,
                    clock(edit.span.start),
                    clock(edit.span.end),
                    edit.zone.map_or("Floating", |z| z.name.name())
                )
            }
        };

        paint_heading(
            ctx,
            x0,
            y,
            phosphor::CALENDAR_DOTS,
            &format!("Meeting change {} of {}", change.index + 1, change.total),
        );
        y += 30.0;
        Label::new(&change.accepted.title)
            .at(x0, y)
            .size(type_size::MD)
            .weight(Weight::Medium)
            .render(ctx);
        y += 28.0;

        Label::new("LAST ACCEPTED")
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
        y += 18.0;
        Label::new(when(&change.accepted))
            .mono()
            .at(x0, y)
            .size(type_size::SM)
            .render(ctx);
        y += 20.0;
        if !change.old_location.is_empty() {
            Label::new(&change.old_location)
                .at(x0, y)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
            y += 22.0;
        }
        y += 12.0;

        Label::new(format!(
            "LATEST ORGANIZER UPDATE · REVISION {}",
            change.latest.sequence
        ))
        .at(x0, y)
        .size(type_size::XS)
        .weight(Weight::Semibold)
        .color(theme.accent_fg())
        .render(ctx);
        y += 18.0;
        Label::new(change.latest.proposed.as_ref().map_or_else(
            || {
                if change.latest.conflicted {
                    "Conflicting updates · wait for a newer invitation".into()
                } else {
                    "Cancelled by organizer".into()
                }
            },
            when,
        ))
        .mono()
        .at(x0, y)
        .size(type_size::SM)
        .render(ctx);
        y += 20.0;
        if !change.latest.location.is_empty() {
            Label::new(&change.latest.location)
                .at(x0, y)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
            y += 24.0;
        }

        Label::new("Open the latest invitation in Mail to save the change or respond.")
            .at(x0, y + 12.0)
            .size(type_size::SM)
            .color(theme.text_secondary())
            .render(ctx);

        let bottom_y = card.y() + card.h() - 48.0;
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
        let mut rx = x0 + cw;
        if change.index + 1 < change.total {
            rx -= 104.0;
            self.control(
                ctx,
                Button::secondary("Next")
                    .lead(phosphor::CARET_RIGHT)
                    .icon_size(14.0),
                rx,
                bottom_y,
                104.0,
                Action::MeetingChange(change.index + 1),
            );
            rx -= space::XS;
        }
        if change.index > 0 {
            rx -= 116.0;
            self.control(
                ctx,
                Button::secondary("Previous")
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                rx,
                bottom_y,
                116.0,
                Action::MeetingChange(change.index - 1),
            );
        }
    }
}
