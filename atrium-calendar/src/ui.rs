//! Calendar's native planner. Fasti is the only persistent writer.
use atrium_calendar::{
    wire::{page, Request},
    CalendarPage, CalendarView, EditScope, Entry, EventEdit, Kind, Span,
};
use atrium_chrome::{
    palette_trigger_hit, truncate_to_width, AppMark, CapsuleTab, CommandPalette,
    CommandPaletteState, HeaderBar, InspectorSection, InspectorShell, InspectorState, InspectorTab,
    PaletteEntry, PrimaryCta, QuickAccessBar, QuickAction, StatusBar, StatusToggle, HEADER_BAR_H,
    STATUS_BAR_H,
};
use chrono::{Datelike, Local, NaiveDate};
use pergola::{
    event::{Event, Key, KeyEventKind},
    geom::Rect,
    layout::FlexStyle,
    node::{Node, TextStyle},
    text_edit::TextEdit,
    theme::{font, radius, space, stroke, type_size, Weight},
    view::Ctx,
    widgets::{phosphor, Segmented, Stepper},
    window::StepResult,
    App, Button, Color, Label, Mutable, SizeSpec, TextField, View, Window, WindowDesc,
};
use std::{
    io,
    path::PathBuf,
    sync::{atomic::AtomicBool, mpsc, Arc},
    time::Duration,
};
use uuid::Uuid;

mod search;
use search::{Results, SearchForm};
mod editor;
use editor::{Editor, Stage};
mod import;
mod invitations;
use import::{Picker, Screen};
mod overview;
use overview::rect;

const PAGE: usize = 6;
const DEFAULT_WIN_W: u32 = 1280;
const DEFAULT_WIN_H: u32 = 720;
const MIN_WIN_W: u32 = 700;
const MIN_WIN_H: u32 = 600;
const INSPECTOR_W: f32 = 264.0;
const WORKDAY: Span = Span {
    start: 540,
    end: 1020,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaletteCmd {
    ViewToday,
    ViewWeek,
    ViewMonth,
    GoToToday,
    PrevPeriod,
    NextPeriod,
    NewEvent,
    NewZonedEvent,
    ToggleFindOpening,
    Search,
    ToggleInspector,
    ShowReminders,
    ImportIcs,
    Settings,
    Refresh,
    Undo,
}

#[derive(Clone, Copy)]
enum Action {
    ReminderPage(Option<usize>),
    SetReminder {
        revision: u64,
        id: Uuid,
        shown: NaiveDate,
        enabled: bool,
    },
    SetSeriesReminder {
        revision: u64,
        id: Uuid,
        from_date: NaiveDate,
        enabled: bool,
    },
    SnoozeReminder {
        slot: atrium_calendar::store::reminders::Slot,
        duration_secs: i64,
    },
    Undo(atrium_calendar::UndoReceipt),
    Resume,
    Load,
    Browse(CalendarView, NaiveDate),
    Settings(bool),
    SetOpening(CalendarView),
    SetZone(bool),
    Today(Option<CalendarView>),
    Save(Kind),
    Hold(Span),
    Release(Uuid),
    Edit(Uuid, EditScope),
    Review(Stage),
    CloseEditor,
    Change(bool),
    SearchPanel(bool),
    Search(Option<usize>),
    OpenHit(Uuid, NaiveDate, u64),
    PickImport,
    CloseImport,
    ApplyInvitation {
        cancellation: bool,
    },
    InvitationPage(usize),
    MeetingChange(usize),
    ChooseSkip(bool),
    ReplyInvitation(portcullis_ipc::calendar::Answer),
    SaveImport,
    ImportPage(usize),
    NewZoned,
    CreateZoned(Kind),
    ChooseFold(bool, atrium_calendar::Fold),
    Find,
    Page(usize),
}

enum Reply {
    Calendar(CalendarPage),
    Results(Results),
    Change(atrium_calendar::store::meeting_changes::ChangeDetail),
    Review(atrium_calendar::store::reminders::Review),
}

struct Planner {
    reminder_page: Mutable<Option<usize>>,
    reminder_review: Mutable<atrium_calendar::store::reminders::Review>,
    import: Mutable<Option<Screen>>,
    undo: Mutable<Option<(atrium_calendar::UndoReceipt, &'static str)>>,
    search: Mutable<Option<SearchForm>>,
    selected_row: Mutable<Option<usize>>,
    calendar_name: String,
    date: Mutable<TextEdit>,
    title: Mutable<TextEdit>,
    start: Mutable<TextEdit>,
    end: Mutable<TextEdit>,
    shown: Mutable<NaiveDate>,
    data: Mutable<Option<CalendarPage>>,
    view: Mutable<Option<CalendarView>>,
    settings: Mutable<bool>,
    zone_field: Mutable<TextEdit>,
    editor: Mutable<Option<Editor>>,
    status: Mutable<String>,
    finding: Mutable<bool>,
    page: Mutable<usize>,
    waiting: Mutable<bool>,
    // Atrium chrome reactive state (all wired to `dirty`).
    window_size: Mutable<(f32, f32)>,
    view_tab: Mutable<usize>,
    inspector: InspectorState,
    insp_sec_details: Mutable<bool>,
    insp_sec_quick: Mutable<bool>,
    quick_kind: Mutable<usize>,
    quick_duration: Mutable<f64>,
    opening_seg: Mutable<usize>,
    palette: CommandPaletteState,
    actions: mpsc::Sender<Action>,
}

fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn time(field: &TextEdit) -> Result<u16, String> {
    let (h, m) = field
        .text()
        .trim()
        .split_once(':')
        .ok_or("Enter times as HH:MM")?;
    if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
        return Err("Enter times as HH:MM".into());
    }
    let (h, m) = (h.parse::<u16>().unwrap(), m.parse::<u16>().unwrap());
    if h > 24 || m >= 60 || (h == 24 && m != 0) {
        return Err("Invalid local time".into());
    }
    Ok(h * 60 + m)
}

fn view_to_tab(view: CalendarView) -> usize {
    match view {
        CalendarView::Today => 0,
        CalendarView::Week => 1,
        CalendarView::Month => 2,
    }
}

fn tab_to_view(tab: usize) -> CalendarView {
    match tab {
        1 => CalendarView::Week,
        2 => CalendarView::Month,
        _ => CalendarView::Today,
    }
}

/// Wraps a composite / absolute-positioned widget subtree in a `free: true`
/// container so `InspectorShell`'s vertical `Node::Stack` shifts every child
/// node cleanly with scroll/flex layout.
pub(super) fn free_box(ctx: &mut Ctx, w: f32, h: f32, draw: impl FnOnce(&mut Ctx)) {
    let box_id = ctx.push(Node::Rect {
        rect: Rect::new(0.0, 0.0, w.max(1.0), h.max(1.0)),
        fill: Color::TRANSPARENT,
        radius: 0.0,
    });
    ctx.set_flex(
        box_id,
        FlexStyle {
            free: true,
            ..FlexStyle::default()
        },
    );
    draw(ctx);
    ctx.pop();
}

/// Computes a centered elevated card rect inside `area` up to `max_w`,
/// adapting smoothly down to `700×600`.
pub(super) fn centered_card_rect(area: Rect, max_w: f32) -> Rect {
    let margin_x = if area.w() >= 860.0 {
        space::LG
    } else {
        space::MD
    };
    let margin_y = space::MD;
    let w = (area.w() - 2.0 * margin_x).clamp(280.0, max_w);
    let h = (area.h() - 2.0 * margin_y).max(240.0);
    let x = area.x() + (area.w() - w) * 0.5;
    let y = area.y() + margin_y;
    Rect::new(x, y, w, h)
}

/// Paints an elevated card surface (`bg_elevated` + `1 px border_default`,
/// `radius::MD`).
pub(super) fn paint_card(ctx: &mut Ctx, r: Rect) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect: r,
        fill: t.border_default(),
        radius: radius::MD,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(
            r.x() + stroke::DEFAULT,
            r.y() + stroke::DEFAULT,
            (r.w() - 2.0 * stroke::DEFAULT).max(1.0),
            (r.h() - 2.0 * stroke::DEFAULT).max(1.0),
        ),
        fill: t.bg_elevated(),
        radius: (radius::MD - stroke::DEFAULT).max(0.0),
    });
}

/// Paints a pinned `15 pt` Semibold heading prefixed with a `16 pt` Phosphor
/// icon in `accent_fg()`.
pub(super) fn paint_heading(ctx: &mut Ctx, x: f32, y: f32, icon: char, title: &str) {
    let t = ctx.theme;
    let ic_st = TextStyle {
        family: font::ICONS.into(),
        size: 16.0,
        weight: Weight::Regular,
        color: t.accent_fg(),
    };
    let ic_s = icon.to_string();
    let ic_m = Node::measure_text(&ic_s, &ic_st);
    ctx.add(Node::Text {
        rect: Rect::new(x, y + 1.0, ic_m.w, ic_m.h),
        content: ic_s,
        style: ic_st,
    });
    Label::new(title)
        .at(x + ic_m.w + space::XS, y)
        .size(type_size::MD)
        .weight(Weight::Semibold)
        .color(t.text_primary())
        .render(ctx);
}

#[derive(Clone)]
struct Root(Arc<Planner>);

impl View for Root {
    fn render(&self, ctx: &mut Ctx) {
        self.0.render_view(ctx);
    }
}

impl Planner {
    fn new(calendar_name: String, today: NaiveDate, dirty: Arc<AtomicBool>, tx: mpsc::Sender<Action>) -> Arc<Self> {
        let field = |s: &str| Mutable::with_dirty(TextEdit::new(s), dirty.clone());
        Arc::new(Self {
            reminder_page: Mutable::with_dirty(None, dirty.clone()),
            reminder_review: Mutable::with_dirty(Default::default(), dirty.clone()),
            import: Mutable::with_dirty(None, dirty.clone()),
            undo: Mutable::with_dirty(None, dirty.clone()),
            search: Mutable::with_dirty(None, dirty.clone()),
            selected_row: Mutable::with_dirty(None, dirty.clone()),
            zone_field: field(""),
            calendar_name,
            date: field(&today.to_string()),
            title: field(""),
            start: field("09:00"),
            end: field("09:30"),
            shown: Mutable::with_dirty(today, dirty.clone()),
            data: Mutable::with_dirty(None, dirty.clone()),
            view: Mutable::with_dirty(None, dirty.clone()),
            settings: Mutable::with_dirty(false, dirty.clone()),
            editor: Mutable::with_dirty(None, dirty.clone()),
            status: Mutable::with_dirty(String::new(), dirty.clone()),
            finding: Mutable::with_dirty(false, dirty.clone()),
            page: Mutable::with_dirty(0, dirty.clone()),
            waiting: Mutable::with_dirty(false, dirty.clone()),
            window_size: Mutable::with_dirty((DEFAULT_WIN_W as f32, DEFAULT_WIN_H as f32), dirty.clone()),
            view_tab: Mutable::with_dirty(0, dirty.clone()),
            inspector: InspectorState::with_dirty(false, dirty.clone()),
            insp_sec_details: Mutable::with_dirty(false, dirty.clone()),
            insp_sec_quick: Mutable::with_dirty(false, dirty.clone()),
            quick_kind: Mutable::with_dirty(0, dirty.clone()),
            quick_duration: Mutable::with_dirty(30.0, dirty.clone()),
            opening_seg: Mutable::with_dirty(0, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty),
            actions: tx,
        })
    }

    fn viewing_zone(&self) -> chrono_tz::Tz {
        self.data
            .get_cloned()
            .map_or(chrono_tz::UTC, |d| d.viewing_zone)
    }

    fn current_view(&self) -> CalendarView {
        self.data
            .get_cloned()
            .map(|d| d.view)
            .or_else(|| self.view.get())
            .unwrap_or(CalendarView::Today)
    }

    fn control(&self, ctx: &mut Ctx, button: Button, x: f32, y: f32, w: f32, action: Action) {
        let tx = self.actions.clone();
        button
            .at(x, y)
            .width(w)
            .on_click(move || {
                let _ = tx.send(action);
            })
            .render(ctx);
    }

    fn open_quick_add(&self) {
        self.settings.set(false);
        self.search.set(None);
        self.editor.set(None);
        self.reminder_page.set(None);
        self.insp_sec_quick.set(false);
        self.inspector.select_tab(0);
        self.inspector.set_open(true);
    }

    fn sync_end_from_duration(&self, mins: f64) {
        if let Ok(start_m) = time(&self.start.get_cloned()) {
            let dur = (mins.round() as u16).clamp(15, 480);
            let end_m = (start_m.saturating_add(dur)).min(1440);
            if end_m > start_m {
                self.end.set(TextEdit::new(&clock(end_m)));
            }
        }
    }

    fn palette_entries(&self) -> Vec<PaletteEntry<PaletteCmd>> {
        let mut entries = vec![
            PaletteEntry::new("New Event (Quick Add)", PaletteCmd::NewEvent)
                .category("Event")
                .shortcut("Ctrl+N"),
            PaletteEntry::new("New Zoned Meeting…", PaletteCmd::NewZonedEvent)
                .category("Event"),
            PaletteEntry::new("Search Events…", PaletteCmd::Search)
                .category("Navigate")
                .shortcut("Ctrl+F"),
            PaletteEntry::new("Go to Today", PaletteCmd::GoToToday)
                .category("Navigate"),
            PaletteEntry::new("Previous Period", PaletteCmd::PrevPeriod)
                .category("Navigate"),
            PaletteEntry::new("Next Period", PaletteCmd::NextPeriod)
                .category("Navigate"),
            PaletteEntry::new("Switch to Today View", PaletteCmd::ViewToday)
                .category("View"),
            PaletteEntry::new("Switch to Week View", PaletteCmd::ViewWeek)
                .category("View"),
            PaletteEntry::new("Switch to Month View", PaletteCmd::ViewMonth)
                .category("View"),
            PaletteEntry::new("Toggle Inspector", PaletteCmd::ToggleInspector)
                .category("View")
                .shortcut("Ctrl+Alt+I"),
            PaletteEntry::new("Find 45-Minute Opening", PaletteCmd::ToggleFindOpening)
                .category("Tools"),
            PaletteEntry::new("Show Reminders", PaletteCmd::ShowReminders)
                .category("Tools"),
            PaletteEntry::new("Import .ics File…", PaletteCmd::ImportIcs)
                .category("Tools"),
            PaletteEntry::new("Calendar Settings…", PaletteCmd::Settings)
                .category("Tools"),
            PaletteEntry::new("Refresh Calendar", PaletteCmd::Refresh)
                .category("Tools")
                .shortcut("Ctrl+R"),
        ];
        if let Some((_, label)) = self.undo.get() {
            entries.push(
                PaletteEntry::new(label, PaletteCmd::Undo)
                    .category("Edit")
                    .shortcut("Ctrl+Z"),
            );
        }
        entries
    }

    fn run_palette_cmd(&self, cmd: PaletteCmd) {
        let view = self.current_view();
        let shown = self.shown.get();
        match cmd {
            PaletteCmd::ViewToday => {
                self.view_tab.set(0);
                let _ = self.actions.send(Action::Today(Some(CalendarView::Today)));
            }
            PaletteCmd::ViewWeek => {
                self.view_tab.set(1);
                let _ = self.actions.send(Action::Browse(CalendarView::Week, shown));
            }
            PaletteCmd::ViewMonth => {
                self.view_tab.set(2);
                let _ = self.actions.send(Action::Browse(CalendarView::Month, shown));
            }
            PaletteCmd::GoToToday => {
                let _ = self.actions.send(Action::Today(Some(view)));
            }
            PaletteCmd::PrevPeriod => {
                if let Some(prev) = view.adjacent(shown, false) {
                    let _ = self.actions.send(Action::Browse(view, prev));
                }
            }
            PaletteCmd::NextPeriod => {
                if let Some(next) = view.adjacent(shown, true) {
                    let _ = self.actions.send(Action::Browse(view, next));
                }
            }
            PaletteCmd::NewEvent => {
                self.open_quick_add();
            }
            PaletteCmd::NewZonedEvent => {
                let _ = self.actions.send(Action::NewZoned);
            }
            PaletteCmd::ToggleFindOpening => {
                let _ = self.actions.send(Action::Find);
            }
            PaletteCmd::Search => {
                let _ = self.actions.send(Action::SearchPanel(true));
            }
            PaletteCmd::ToggleInspector => {
                self.inspector.toggle();
            }
            PaletteCmd::ShowReminders => {
                self.settings.set(false);
                self.search.set(None);
                self.editor.set(None);
                self.inspector.select_tab(1);
                self.inspector.set_open(true);
            }
            PaletteCmd::ImportIcs => {
                let _ = self.actions.send(Action::PickImport);
            }
            PaletteCmd::Settings => {
                let _ = self.actions.send(Action::Settings(!self.settings.get()));
            }
            PaletteCmd::Refresh => {
                let _ = self.actions.send(Action::Resume);
            }
            PaletteCmd::Undo => {
                if let Some((receipt, _)) = self.undo.get() {
                    let _ = self.actions.send(Action::Undo(receipt));
                }
            }
        }
    }

    /// Global key chord & Command Palette interceptor invoked via `Window::step_with`
    /// before `TextField` swallows keys.
    fn intercept_key(&self, ev: &Event) -> bool {
        if palette_trigger_hit(ev) {
            self.palette.toggle();
            return true;
        }
        if self.palette.is_open() {
            let entries = self.palette_entries();
            if let Some(choice) = self.palette.handle_key(ev, &entries) {
                if let Some(cmd) = choice {
                    self.run_palette_cmd(cmd);
                }
                return true;
            }
            return false;
        }
        let Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers,
            chars,
        } = ev
        else {
            return false;
        };
        let accel = modifiers.ctrl || modifiers.meta;
        if !accel {
            return false;
        }
        if modifiers.alt && !modifiers.shift && chars.eq_ignore_ascii_case("i") {
            self.inspector.toggle();
            return true;
        }
        if !modifiers.alt && !modifiers.shift {
            if chars.eq_ignore_ascii_case("f") {
                let _ = self.actions.send(Action::SearchPanel(true));
                return true;
            }
            if chars.eq_ignore_ascii_case("n") {
                self.open_quick_add();
                return true;
            }
            if chars.eq_ignore_ascii_case("r") {
                let _ = self.actions.send(Action::Resume);
                return true;
            }
            if chars.eq_ignore_ascii_case("z") {
                if let Some((receipt, _)) = self.undo.get() {
                    let _ = self.actions.send(Action::Undo(receipt));
                    return true;
                }
            }
        }
        false
    }

    fn period_title(&self) -> String {
        let shown = self.shown.get();
        if self.search.get_cloned().is_some() {
            return "Search".into();
        }
        if self.editor.get_cloned().is_some() {
            return "Event Editor".into();
        }
        if self.import.get_cloned().is_some() {
            return "Import & Invitations".into();
        }
        if self.settings.get() {
            return "Settings".into();
        }
        if self.reminder_page.get().is_some() {
            return "Reminders".into();
        }
        match self.view.get() {
            None => self.calendar_name.clone(),
            Some(CalendarView::Today) => shown.format("%b %-d, %Y").to_string(),
            Some(view @ CalendarView::Week) => format!(
                "Week of {}",
                view.dates(shown)
                    .next()
                    .unwrap_or(shown)
                    .format("%b %-d, %Y")
            ),
            Some(CalendarView::Month) => shown.format("%B %Y").to_string(),
        }
    }

    /// True when the active modal sub-view renders its own primary CTA so
    /// `HeaderBar` omits `+ Event` and the window stays strictly `<= 1`
    /// `accent_fill` CTA.
    fn subview_has_primary_cta(&self) -> bool {
        if self.search.get_cloned().is_some() {
            return true;
        }
        if let Some(edit) = self.editor.get_cloned() {
            return !matches!(edit.stage, Stage::ReviewDelete);
        }
        matches!(
            self.import.get_cloned(),
            Some(Screen::Ready { .. } | Screen::Existing(_) | Screen::Invitation(_))
        )
    }

    fn request(&self, action: Action) -> Result<Request, String> {
        if matches!(action, Action::ApplyInvitation { .. }) {
            let Some(Screen::Invitation(sheet)) = self.import.get_cloned() else {
                return Err("Review the invitation first".into());
            };
            return sheet.save();
        }
        if matches!(action, Action::SaveImport) {
            let Some(Screen::Ready {
                revision, token, ..
            }) = self.import.get_cloned()
            else {
                return Err("Review the file first".into());
            };
            return Ok(Request::SaveImport { revision, token });
        }
        if let Action::Undo(receipt) = action {
            return Ok(Request::Undo { receipt });
        }
        if let Action::MeetingChange(index) = action {
            return Ok(Request::MeetingChange { index });
        }
        if let Action::Search(offset) = action {
            let form = self.search.get_cloned().ok_or("Open Search first")?;
            return form.request(offset);
        }
        if let Action::OpenHit(id, date, revision) = action {
            return Ok(Request::OpenSearchHit { revision, id, date });
        }
        if matches!(action, Action::Resume) {
            let date = self.shown.get();
            return Ok(Request::Browse {
                date,
                view: self.view.get(),
            });
        }
        if let Action::Browse(view, date) = action {
            return Ok(Request::Browse {
                date,
                view: Some(view),
            });
        }
        if let Action::Today(view) = action {
            return Ok(Request::Today { view });
        }
        if let Action::SetZone(follow) = action {
            let data = self.data.get_cloned().ok_or("Refresh Calendar first")?;
            let pinned = if follow {
                None
            } else {
                Some(
                    atrium_calendar::zone::parse_name(self.zone_field.get_cloned().text())
                        .ok_or("Enter a time zone such as Europe/London")?,
                )
            };
            return Ok(Request::SetViewingZone {
                revision: data.revision,
                pinned,
                date: data.date,
                view: data.view,
            });
        }
        if let Action::SetOpening(opening_view) = action {
            let data = self.data.get_cloned().ok_or("Refresh Calendar first")?;
            let date = self.shown.get();
            return Ok(Request::SetOpeningView {
                revision: data.revision,
                opening_view,
                date,
                view: data.view,
            });
        }
        if let Action::SetReminder {
            revision,
            id,
            shown,
            enabled,
        } = action
        {
            if let Some(ed) = self.editor.get_cloned() {
                ed.check_saved()?;
            }
            return Ok(Request::SetReminder {
                revision,
                id,
                shown,
                enabled,
            });
        }
        if let Action::SetSeriesReminder {
            revision,
            id,
            from_date,
            enabled,
        } = action
        {
            if let Some(ed) = self.editor.get_cloned() {
                ed.check_saved()?;
            }
            return Ok(Request::SetSeriesReminder {
                revision,
                id,
                from_date,
                enabled,
            });
        }
        if let Action::SnoozeReminder {
            slot,
            duration_secs,
        } = action
        {
            return Ok(Request::SnoozeReminder {
                slot,
                duration_secs,
            });
        }
        if let Action::CreateZoned(kind) = action {
            return self
                .editor
                .get_cloned()
                .ok_or("Open the zoned event form first")?
                .create(kind);
        }
        if let Action::Change(delete) = action {
            return self
                .editor
                .get_cloned()
                .ok_or("Open the event first")?
                .request(delete);
        }
        let date = self
            .date
            .get_cloned()
            .text()
            .trim()
            .parse::<NaiveDate>()
            .map_err(|_| "Enter a date as YYYY-MM-DD")?;
        if matches!(action, Action::Load) {
            return Ok(Request::Browse {
                date,
                view: self.view.get(),
            });
        }
        if date != self.shown.get() {
            return Err("Open the selected day first".into());
        }
        let revision = self
            .data
            .get_cloned()
            .ok_or("Refresh the day first")?
            .revision;
        if let Action::Release(id) = action {
            return Ok(Request::Release { revision, date, id });
        }
        let (kind, span, title) = match action {
            Action::Hold(span) => (Kind::Hold, span, "Preparation".to_string()),
            Action::Save(kind) => {
                let span = match kind {
                    Kind::AllDay => Span {
                        start: 0,
                        end: 1440,
                    },
                    _ => Span {
                        start: time(&self.start.get_cloned())?,
                        end: time(&self.end.get_cloned())?,
                    },
                };
                (
                    kind,
                    span,
                    self.title.get_cloned().text().trim().to_string(),
                )
            }
            _ => return Err("Unexpected calendar action".into()),
        };
        let entry = Entry {
            import_hash: None,
            invitation: None,
            excluded: Vec::new(),
            zone: None,
            source: None,
            id: Uuid::new_v4(),
            date,
            title,
            span,
            kind,
        };
        entry.validate()?;
        Ok(Request::Add { revision, entry })
    }

    fn render_view(self: &Arc<Self>, ctx: &mut Ctx) {
        let (raw_w, raw_h) = self.window_size.get();
        let win_w = raw_w.max(360.0);
        let win_h = raw_h.max(280.0);
        let theme = ctx.theme;

        // Window canvas backdrop
        rect(ctx, 0.0, 0.0, win_w, win_h, theme.bg_canvas());

        let shown = self.shown.get();
        let data = self.data.get_cloned();
        let cur_view = self.current_view();
        let review = self.reminder_review.get_cloned();
        let search = self.search.get_cloned();
        let editor = self.editor.get_cloned();
        let import_screen = self.import.get_cloned();
        let in_settings = self.settings.get();
        let rem_page = self.reminder_page.get();

        // ── 1. Top Atrium Signature HeaderBar (38 px) ──
        let prev_date = cur_view.adjacent(shown, false);
        let next_date = cur_view.adjacent(shown, true);
        let tx_prev = self.actions.clone();
        let tx_today = self.actions.clone();
        let tx_next = self.actions.clone();
        let tx_refresh = self.actions.clone();
        let undo_info = self.undo.get();
        let tx_undo = self.actions.clone();
        let qa = QuickAccessBar::new()
            .action(
                QuickAction::new(
                    "Previous",
                    phosphor::CARET_LEFT,
                    "Previous period",
                    move || {
                        if let Some(d) = prev_date {
                            let _ = tx_prev.send(Action::Browse(cur_view, d));
                        }
                    },
                )
                .enabled(prev_date.is_some()),
            )
            .action(QuickAction::new(
                "Today",
                phosphor::CALENDAR_CHECK,
                "Go to Today",
                move || {
                    let _ = tx_today.send(Action::Today(Some(cur_view)));
                },
            ))
            .action(
                QuickAction::new("Next", phosphor::CARET_RIGHT, "Next period", move || {
                    if let Some(d) = next_date {
                        let _ = tx_next.send(Action::Browse(cur_view, d));
                    }
                })
                .enabled(next_date.is_some()),
            )
            .refresh(move || {
                let _ = tx_refresh.send(Action::Resume);
            })
            .undo(
                undo_info.is_some(),
                undo_info.map(|(_, l)| l),
                move || {
                    if let Some((receipt, _)) = undo_info {
                        let _ = tx_undo.send(Action::Undo(receipt));
                    }
                },
            );

        let tabs = vec![
            CapsuleTab::new("Today"),
            CapsuleTab::new("Week"),
            CapsuleTab::new("Month"),
        ];
        let tx_tab = self.actions.clone();
        let pal_state = self.palette.clone();
        let insp_for_toggle = self.inspector.clone();
        let insp_for_bell = self.inspector.clone();
        let has_unread_reminders = review.upcoming > 0;
        let bell_active = has_unread_reminders
            || rem_page.is_some()
            || (self.inspector.is_open() && self.inspector.active_tab.get() == 1);
        let bell_icon = if has_unread_reminders {
            phosphor::BELL_RINGING
        } else {
            phosphor::BELL
        };
        let bell_tip = if review.items.is_empty() {
            "Reminders".to_string()
        } else {
            format!(
                "Reminders ({} current, {} history)",
                review.upcoming, review.history
            )
        };
        let tx_import = self.actions.clone();
        let tx_settings = self.actions.clone();
        let mut hdr = HeaderBar::new(win_w)
            .app_mark(AppMark::new(phosphor::CALENDAR_DOTS, "Atrium Calendar"))
            .title(self.period_title(), false)
            .quick_access(qa)
            .capsule_tabs(self.view_tab.clone(), tabs)
            .on_tab_change(move |idx| {
                let next = tab_to_view(idx);
                let action = if next == CalendarView::Today {
                    Action::Today(Some(next))
                } else {
                    Action::Browse(next, shown)
                };
                let _ = tx_tab.send(action);
            })
            .on_command_palette(move || {
                pal_state.toggle();
            })
            .inspector_toggle(self.inspector.is_open(), move || {
                insp_for_toggle.toggle();
            })
            .right_action(
                QuickAction::new("Reminders", bell_icon, bell_tip, move || {
                    if insp_for_bell.is_open() && insp_for_bell.active_tab.get() == 1 {
                        insp_for_bell.set_open(false);
                    } else {
                        insp_for_bell.select_tab(1);
                        insp_for_bell.set_open(true);
                    }
                })
                .active(bell_active),
            )
            .right_action(QuickAction::new(
                "Import",
                phosphor::UPLOAD_SIMPLE,
                "Import .ics file…",
                move || {
                    let _ = tx_import.send(Action::PickImport);
                },
            ))
            .right_action(
                QuickAction::new("Settings", phosphor::GEAR, "Calendar Settings", move || {
                    let _ = tx_settings.send(Action::Settings(!in_settings));
                })
                .active(in_settings),
            );

        if !self.subview_has_primary_cta() {
            let p_cta = Arc::clone(self);
            hdr = hdr.primary_cta(
                PrimaryCta::new("+ Event", Some(phosphor::CALENDAR_PLUS), move || {
                    p_cta.open_quick_add();
                })
                .tooltip("New Event  Ctrl+N"),
            );
        }
        hdr.render(ctx);

        // ── 2. Content & Collapsible Right InspectorShell (264 px) ──
        let top_y = HEADER_BAR_H;
        let body_h = (win_h - HEADER_BAR_H - STATUS_BAR_H).max(120.0);
        let is_modal = import_screen.is_some()
            || search.is_some()
            || editor.is_some()
            || in_settings
            || rem_page.is_some();
        let show_inspector = self.inspector.is_open() && !is_modal && !self.waiting.get();
        let insp_w = if win_w < 640.0 {
            (win_w * 0.42).min(INSPECTOR_W)
        } else {
            INSPECTOR_W
        };
        let main_w = if show_inspector {
            (win_w - insp_w).max(320.0)
        } else {
            win_w
        };
        let main_area = Rect::new(0.0, top_y, main_w, body_h);

        if self.waiting.get() {
            Label::new("Loading calendar…")
                .at(space::LG, top_y + space::LG)
                .size(type_size::SM)
                .color(theme.text_secondary())
                .render(ctx);
        } else if let Some(screen) = import_screen {
            self.render_import(ctx, screen, main_area);
        } else if let Some(form) = search {
            form.render(self, ctx, main_area);
        } else if let Some(edit) = editor {
            self.render_editor(ctx, &edit, main_area);
        } else if let Some(data) = data.clone() {
            if in_settings {
                self.render_settings(ctx, &data, main_area);
            } else if let Some(page) = rem_page {
                self.render_reminders_page(ctx, &data, &review, page, main_area);
            } else if data.view == CalendarView::Today {
                self.agenda(ctx, data, main_area, show_inspector);
            } else {
                self.overview(ctx, shown, &data, main_area);
            }
        } else {
            let card = centered_card_rect(main_area, 560.0);
            paint_card(ctx, card);
            let x0 = card.x() + space::LG;
            let y0 = card.y() + space::LG;
            paint_heading(ctx, x0, y0, phosphor::CALENDAR_DOTS, &self.calendar_name);
            let msg = self.status.get_cloned();
            Label::new(if msg.is_empty() {
                "Waiting for Fasti calendar service…".to_string()
            } else {
                msg
            })
            .at(x0, y0 + 34.0)
            .size(type_size::SM)
            .color(theme.text_secondary())
            .render(ctx);
            self.control(
                ctx,
                Button::secondary("Refresh")
                    .lead(phosphor::ARROWS_CLOCKWISE)
                    .icon_size(14.0),
                x0,
                y0 + 70.0,
                124.0,
                Action::Resume,
            );
        }

        if show_inspector {
            let insp_rect = Rect::new(win_w - insp_w, top_y, insp_w, body_h);
            let p_ev = Arc::clone(self);
            let p_rem = Arc::clone(self);
            let insp_tabs = vec![
                InspectorTab::new("Event", move |ctx, inner_w| {
                    p_ev.render_inspector_event(ctx, inner_w);
                })
                .icon(phosphor::CALENDAR_DOTS),
                InspectorTab::new("Reminders", move |ctx, inner_w| {
                    p_rem.render_inspector_reminders(ctx, inner_w);
                })
                .icon(phosphor::BELL),
            ];
            InspectorShell::new(self.inspector.clone(), insp_rect, insp_tabs).render(ctx);
        }

        // ── 3. Bottom StatusBar (28 px) ──
        let status_y = win_h - STATUS_BAR_H;
        let status_text = self.status.get_cloned();
        let zone_name = self.viewing_zone().name().to_string();
        let meeting_changes = data.as_ref().map_or(0, |d| d.meeting_changes);
        let reminder_count = review.items.len();

        let tx_mc = self.actions.clone();
        let insp_status_rem = self.inspector.clone();
        let tx_rem_page = self.actions.clone();
        let toggles = vec![
            StatusToggle::new(
                "Meeting changes",
                phosphor::ENVELOPE_SIMPLE,
                format!("Meeting changes ({meeting_changes})"),
                meeting_changes > 0,
                move || {
                    let _ = tx_mc.send(Action::MeetingChange(0));
                },
            )
            .enabled(meeting_changes > 0),
            StatusToggle::new(
                "Reminders",
                if review.upcoming > 0 {
                    phosphor::BELL_RINGING
                } else {
                    phosphor::BELL
                },
                format!("Reminders ({reminder_count})"),
                reminder_count > 0 || rem_page.is_some(),
                move || {
                    if reminder_count > 6 {
                        let _ = tx_rem_page.send(Action::ReminderPage(Some(0)));
                    } else if insp_status_rem.is_open() && insp_status_rem.active_tab.get() == 1 {
                        insp_status_rem.set_open(false);
                    } else {
                        insp_status_rem.select_tab(1);
                        insp_status_rem.set_open(true);
                    }
                },
            ),
        ];

        let mut right_summary_parts = Vec::new();
        if meeting_changes > 0 {
            right_summary_parts.push(format!("Meeting changes ({meeting_changes})"));
        }
        if reminder_count > 0 {
            right_summary_parts.push(format!("Reminders ({reminder_count})"));
        }
        let right_summary = right_summary_parts.join(" · ");

        let mut sb = StatusBar::new(Rect::new(0.0, status_y, win_w, STATUS_BAR_H))
            .left_slot(move |ctx, r| {
                let t = ctx.theme;
                let mut lx = r.x();
                // Quiet viewing timezone badge (`CLOCK` + zone name)
                let ic_st = TextStyle {
                    family: font::ICONS.into(),
                    size: 14.0,
                    weight: Weight::Regular,
                    color: t.text_tertiary(),
                };
                let ic_s = phosphor::CLOCK.to_string();
                let ic_m = Node::measure_text(&ic_s, &ic_st);
                ctx.add(Node::Text {
                    rect: Rect::new(lx, r.y() + (r.h() - ic_m.h) * 0.5, ic_m.w, ic_m.h),
                    content: ic_s,
                    style: ic_st,
                });
                lx += ic_m.w + space::XXS;

                let zn_st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Medium,
                    color: t.text_secondary(),
                };
                let zn_max = (r.w() * 0.45).max(40.0);
                let zn_disp = truncate_to_width(&zone_name, &zn_st, zn_max);
                let zn_m = Node::measure_text(&zn_disp, &zn_st);
                ctx.add(Node::Text {
                    rect: Rect::new(lx, r.y() + (r.h() - zn_m.h) * 0.5, zn_m.w, zn_m.h),
                    content: zn_disp,
                    style: zn_st,
                });
                lx += zn_m.w + space::XS;

                if !status_text.is_empty() {
                    let avail = (r.x() + r.w() - lx).max(0.0);
                    if avail > 20.0 {
                        let st_style = TextStyle {
                            family: font::SANS.into(),
                            size: type_size::XS,
                            weight: Weight::Regular,
                            color: t.text_secondary(),
                        };
                        let disp =
                            truncate_to_width(&format!("·  {status_text}"), &st_style, avail);
                        if !disp.is_empty() {
                            let sm = Node::measure_text(&disp, &st_style);
                            ctx.add(Node::Text {
                                rect: Rect::new(
                                    lx,
                                    r.y() + (r.h() - sm.h) * 0.5,
                                    sm.w.min(avail),
                                    sm.h,
                                ),
                                content: disp,
                                style: st_style,
                            });
                        }
                    }
                }
            })
            .toggles(toggles);
        if !right_summary.is_empty() {
            sb = sb.right_text(right_summary);
        }
        sb.render(ctx);

        // ── 4. Command Palette Overlay (Ctrl+Shift+P) ──
        if self.palette.is_open() {
            let entries = self.palette_entries();
            let p_pick = Arc::clone(self);
            CommandPalette::new(
                self.palette.clone(),
                &entries,
                win_w,
                win_h,
                move |cmd| p_pick.run_palette_cmd(cmd),
            )
            .placeholder("Type a calendar command… (Enter to run, Esc to close)")
            .render(ctx);
        }
    }

    fn render_settings(&self, ctx: &mut Ctx, data: &CalendarPage, area: Rect) {
        let theme = ctx.theme;
        let card = centered_card_rect(area, 680.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        self.control(
            ctx,
            Button::secondary("Back to calendar")
                .lead(phosphor::ARROW_LEFT)
                .icon_size(14.0),
            x0,
            y,
            152.0,
            Action::Settings(false),
        );
        paint_heading(ctx, x0 + 168.0, y + 6.0, phosphor::GEAR, "Calendar settings");
        y += 48.0;

        Label::new("OPENING VIEW")
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
        y += 20.0;
        Label::new(format!(
            "{} opens in {}.",
            self.calendar_name,
            data.opening_view.label()
        ))
        .at(x0, y)
        .size(type_size::SM)
        .color(theme.text_secondary())
        .render(ctx);
        y += 26.0;

        let desired_seg = view_to_tab(data.opening_view);
        if self.opening_seg.get() != desired_seg {
            self.opening_seg.set(desired_seg);
        }
        let tx_open = self.actions.clone();
        Segmented::new(self.opening_seg.clone(), ["Today", "Week", "Month"])
            .at(x0, y)
            .width(300.0_f32.min(cw))
            .on_change(move |idx| {
                let _ = tx_open.send(Action::SetOpening(tab_to_view(idx)));
            })
            .render(ctx);
        y += 54.0;

        rect(ctx, x0, y, cw, stroke::DEFAULT, theme.border_default());
        y += space::MD;

        Label::new("VIEWING TIME ZONE")
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
        y += 20.0;
        let current = if data.pinned_zone.is_none() {
            format!("Follows this device · {}", data.viewing_zone)
        } else {
            format!("Fixed for this calendar · {}", data.viewing_zone)
        };
        Label::new(current)
            .at(x0, y)
            .size(type_size::SM)
            .color(theme.text_primary())
            .render(ctx);
        y += 28.0;

        self.control(
            ctx,
            Button::secondary("Follow device")
                .lead(phosphor::CLOCK)
                .icon_size(14.0)
                .active(data.pinned_zone.is_none()),
            x0,
            y,
            156.0,
            Action::SetZone(true),
        );
        y += 44.0;

        let apply_w = 148.0;
        let field_w = (cw - apply_w - space::XS).clamp(160.0, 320.0);
        TextField::new(self.zone_field.clone())
            .key(118)
            .placeholder("Europe/London")
            .at(x0, y)
            .width(field_w)
            .render(ctx);
        self.control(
            ctx,
            Button::secondary("Use this zone")
                .lead(phosphor::GLOBE)
                .icon_size(14.0),
            x0 + field_w + space::XS,
            y,
            apply_w,
            Action::SetZone(false),
        );
    }

    fn render_reminders_page(
        &self,
        ctx: &mut Ctx,
        data: &CalendarPage,
        review: &atrium_calendar::store::reminders::Review,
        page: usize,
        area: Rect,
    ) {
        let theme = ctx.theme;
        let card = centered_card_rect(area, 760.0);
        paint_card(ctx, card);
        let x0 = card.x() + space::LG;
        let cw = (card.w() - 2.0 * space::LG).max(200.0);
        let mut y = card.y() + space::MD;

        self.control(
            ctx,
            Button::secondary("Back to calendar")
                .lead(phosphor::ARROW_LEFT)
                .icon_size(14.0),
            x0,
            y,
            152.0,
            Action::ReminderPage(None),
        );
        paint_heading(ctx, x0 + 168.0, y + 6.0, phosphor::BELL, "Reminders");
        y += 44.0;

        Label::new(format!(
            "{} current · {} in history",
            review.upcoming, review.history
        ))
        .at(x0, y)
        .size(type_size::XS)
        .weight(Weight::Semibold)
        .color(theme.text_secondary())
        .render(ctx);
        y += 24.0;

        let page = page.min(review.items.len().saturating_sub(1) / 6);
        let snooze_w = 120.0;
        let text_max_w = (cw - snooze_w - space::MD).max(120.0);
        let row_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: theme.text_primary(),
        };

        for (i, item) in review.items.iter().skip(page * 6).take(6).enumerate() {
            let ry = y + 46.0 * i as f32;
            if let Some(at) = chrono::DateTime::from_timestamp(item.due, 0) {
                let at = at.with_timezone(&data.viewing_zone);
                let label = if let Some(until) = item
                    .snoozed_until
                    .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                {
                    let until = until.with_timezone(&data.viewing_zone);
                    format!("Snoozed until {} · {}", until.format("%H:%M"), item.title)
                } else {
                    format!(
                        "{} · {} · {}",
                        if item.history { "History" } else { "Current" },
                        at.format("%b %d %H:%M"),
                        item.title
                    )
                };
                let disp = truncate_to_width(&label, &row_st, text_max_w);
                Label::new(disp)
                    .at(x0, ry + 6.0)
                    .size(type_size::SM)
                    .render(ctx);
                if !item.history && item.snoozed_until.is_none() {
                    if let Some(slot) = item.slot {
                        self.control(
                            ctx,
                            Button::secondary("Snooze 10m")
                                .lead(phosphor::CLOCK)
                                .icon_size(14.0),
                            x0 + cw - snooze_w,
                            ry,
                            snooze_w,
                            Action::SnoozeReminder {
                                slot,
                                duration_secs:
                                    atrium_calendar::store::reminders::DEFAULT_SNOOZE_SECONDS,
                            },
                        );
                    }
                }
                rect(ctx, x0, ry + 38.0, cw, stroke::DEFAULT, theme.border_default());
            }
        }

        let nav_y = card.y() + card.h() - 48.0;
        if page > 0 {
            self.control(
                ctx,
                Button::secondary("Previous")
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                x0,
                nav_y,
                114.0,
                Action::ReminderPage(Some(page - 1)),
            );
        }
        if (page + 1) * 6 < review.items.len() {
            self.control(
                ctx,
                Button::secondary("Next")
                    .lead(phosphor::CARET_RIGHT)
                    .icon_size(14.0),
                x0 + 126.0,
                nav_y,
                114.0,
                Action::ReminderPage(Some(page + 1)),
            );
        }
    }

    fn render_inspector_event(self: &Arc<Self>, ctx: &mut Ctx, inner_w: f32) {
        let theme = ctx.theme;
        let data = self.data.get_cloned();
        let shown = self.shown.get();

        // ── Section 1: Selected Event Details ──
        InspectorSection::new("Selected Event", inner_w)
            .collapsible(self.insp_sec_details.clone())
            .show(ctx, |ctx| {
                let selected_entry = data.as_ref().and_then(|page| {
                    let day_rows: Vec<Entry> = page.on(shown).collect();
                    self.selected_row
                        .get()
                        .and_then(|idx| day_rows.get(idx).cloned())
                        .or_else(|| day_rows.first().cloned())
                });

                if let (Some(page), Some(entry)) = (data.as_ref(), selected_entry) {
                    let title_st = TextStyle {
                        family: font::SANS.into(),
                        size: type_size::SM,
                        weight: Weight::Semibold,
                        color: theme.text_primary(),
                    };
                    let title_disp = truncate_to_width(&entry.title, &title_st, inner_w);
                    free_box(ctx, inner_w, 20.0, |ctx| {
                        Label::new(title_disp)
                            .at(0.0, 2.0)
                            .size(type_size::SM)
                            .weight(Weight::Semibold)
                            .render(ctx);
                    });

                    // Time row with CLOCK icon
                    let time_text = if entry.kind == Kind::AllDay {
                        format!("{} · All day", shown)
                    } else if let Some(src) = entry.source {
                        format!("{} · {}", shown, src.clock_label())
                    } else {
                        format!(
                            "{} · {}–{}",
                            shown,
                            clock(entry.span.start),
                            clock(entry.span.end)
                        )
                    };
                    free_box(ctx, inner_w, 20.0, |ctx| {
                        paint_meta_row(ctx, inner_w, phosphor::CLOCK, &time_text, theme.text_secondary());
                    });

                    // Recurrence row with REPEAT icon (when applicable)
                    if entry.series_id().is_some() {
                        let rec = match entry.kind {
                            Kind::Weekly => "Repeats weekly".to_string(),
                            Kind::Occurrence { original, .. } => {
                                format!("Weekly occurrence (from {original})")
                            }
                            _ => "Recurring".to_string(),
                        };
                        free_box(ctx, inner_w, 20.0, |ctx| {
                            paint_meta_row(ctx, inner_w, phosphor::REPEAT, &rec, theme.accent_fg());
                        });
                    }

                    // Location or Timezone row with MAP_PIN icon
                    let place_or_zone = entry
                        .invitation
                        .as_ref()
                        .filter(|o| !o.location.is_empty())
                        .map(|o| o.location.clone())
                        .or_else(|| entry.zone.map(|z| z.name.name().to_string()))
                        .unwrap_or_else(|| format!("Local ({})", page.viewing_zone));
                    free_box(ctx, inner_w, 20.0, |ctx| {
                        paint_meta_row(
                            ctx,
                            inner_w,
                            phosphor::MAP_PIN,
                            &place_or_zone,
                            theme.text_secondary(),
                        );
                    });

                    // Reminder toggle row (for timed/weekly events)
                    if matches!(
                        entry.kind,
                        Kind::Appointment | Kind::Weekly | Kind::Occurrence { .. }
                    ) {
                        let slot = atrium_calendar::store::reminders::Slot::for_row(&entry, shown);
                        let enabled = page.reminder_enabled_for(slot);
                        let tx_rem = self.actions.clone();
                        let rev = page.revision;
                        let eid = entry.id;
                        free_box(ctx, inner_w, 28.0, |ctx| {
                            Button::secondary(if enabled {
                                "Reminder on"
                            } else {
                                "Remind at start"
                            })
                            .compact()
                            .lead(if enabled {
                                phosphor::BELL_RINGING
                            } else {
                                phosphor::BELL
                            })
                            .icon_size(14.0)
                            .active(enabled)
                            .at(0.0, 2.0)
                            .width(inner_w)
                            .on_click(move || {
                                let _ = tx_rem.send(Action::SetReminder {
                                    revision: rev,
                                    id: eid,
                                    shown,
                                    enabled: !enabled,
                                });
                            })
                            .render(ctx);
                        });
                    }

                    // Action buttons row
                    free_box(ctx, inner_w, 30.0, |ctx| {
                        let half = (inner_w - space::XS) * 0.5;
                        match entry.kind {
                            Kind::Hold => {
                                let tx = self.actions.clone();
                                let eid = entry.id;
                                Button::secondary("Release hold")
                                    .compact()
                                    .lead(phosphor::TRASH_SIMPLE)
                                    .icon_size(14.0)
                                    .at(0.0, 2.0)
                                    .width(inner_w)
                                    .on_click(move || {
                                        let _ = tx.send(Action::Release(eid));
                                    })
                                    .render(ctx);
                            }
                            _ if entry.series_id().is_some() => {
                                let tx1 = self.actions.clone();
                                let tx2 = self.actions.clone();
                                let eid = entry.id;
                                Button::secondary("Edit")
                                    .compact()
                                    .lead(phosphor::PENCIL_SIMPLE)
                                    .icon_size(14.0)
                                    .at(0.0, 2.0)
                                    .width(half)
                                    .on_click(move || {
                                        let _ = tx1.send(Action::Edit(eid, EditScope::ThisEvent));
                                    })
                                    .render(ctx);
                                Button::secondary("Series…")
                                    .compact()
                                    .lead(phosphor::REPEAT)
                                    .icon_size(14.0)
                                    .at(half + space::XS, 2.0)
                                    .width(half)
                                    .on_click(move || {
                                        let _ = tx2.send(Action::Edit(eid, EditScope::WholeSeries));
                                    })
                                    .render(ctx);
                            }
                            _ => {
                                let tx = self.actions.clone();
                                let eid = entry.id;
                                Button::secondary("Edit event…")
                                    .compact()
                                    .lead(phosphor::PENCIL_SIMPLE)
                                    .icon_size(14.0)
                                    .at(0.0, 2.0)
                                    .width(inner_w)
                                    .on_click(move || {
                                        let _ = tx.send(Action::Edit(eid, EditScope::ThisEvent));
                                    })
                                    .render(ctx);
                            }
                        }
                    });
                } else {
                    free_box(ctx, inner_w, 36.0, |ctx| {
                        Label::new("Click any event on the agenda")
                            .at(0.0, 2.0)
                            .size(type_size::XS)
                            .color(theme.text_secondary())
                            .render(ctx);
                        Label::new("to inspect or edit its details.")
                            .at(0.0, 18.0)
                            .size(type_size::XS)
                            .color(theme.text_secondary())
                            .render(ctx);
                    });
                }
            });

        // ── Section 2: Quick Add (Segmented + Stepper + TextFields) ──
        InspectorSection::new("Quick Add", inner_w)
            .collapsible(self.insp_sec_quick.clone())
            .show_divider(false)
            .show(ctx, |ctx| {
                // Event kind Segmented control
                free_box(ctx, inner_w, 28.0, |ctx| {
                    Segmented::new(self.quick_kind.clone(), ["Event", "Weekly", "All day"])
                        .compact()
                        .at(0.0, 2.0)
                        .width(inner_w)
                        .render(ctx);
                });

                // Title field
                free_box(ctx, inner_w, 50.0, |ctx| {
                    Label::new("Title")
                        .at(0.0, 0.0)
                        .size(type_size::XS)
                        .color(theme.text_secondary())
                        .render(ctx);
                    TextField::new(self.title.clone())
                        .key(300)
                        .placeholder("Meeting title")
                        .at(0.0, 16.0)
                        .width(inner_w)
                        .render(ctx);
                });

                // Date field
                free_box(ctx, inner_w, 50.0, |ctx| {
                    Label::new("Date (YYYY-MM-DD)")
                        .at(0.0, 0.0)
                        .size(type_size::XS)
                        .color(theme.text_secondary())
                        .render(ctx);
                    TextField::new(self.date.clone())
                        .key(301)
                        .at(0.0, 16.0)
                        .width(inner_w)
                        .render(ctx);
                });

                let kind_idx = self.quick_kind.get();
                if kind_idx != 2 {
                    // Start time + Duration Stepper row
                    let half = (inner_w - space::XS) * 0.5;
                    let p_step = Arc::clone(self);
                    free_box(ctx, inner_w, 50.0, |ctx| {
                        Label::new("Start")
                            .at(0.0, 0.0)
                            .size(type_size::XS)
                            .color(theme.text_secondary())
                            .render(ctx);
                        TextField::new(self.start.clone())
                            .key(302)
                            .at(0.0, 16.0)
                            .width(half)
                            .render(ctx);
                        Label::new("Duration")
                            .at(half + space::XS, 0.0)
                            .size(type_size::XS)
                            .color(theme.text_secondary())
                            .render(ctx);
                        Stepper::new(self.quick_duration.clone(), 15.0, 480.0, 15.0)
                            .suffix("m")
                            .at(half + space::XS, 18.0)
                            .width(half)
                            .height(28.0)
                            .on_change(move |mins| p_step.sync_end_from_duration(mins))
                            .render(ctx);
                    });
                }

                // Add & Zoned buttons (secondary — HeaderBar owns the single accent_fill CTA)
                let save_kind = match kind_idx {
                    1 => Kind::Weekly,
                    2 => Kind::AllDay,
                    _ => Kind::Appointment,
                };
                let half = (inner_w - space::XS) * 0.5;
                let tx_add = self.actions.clone();
                let tx_zoned = self.actions.clone();
                free_box(ctx, inner_w, 30.0, |ctx| {
                    Button::secondary("Add to day")
                        .compact()
                        .lead(phosphor::CALENDAR_PLUS)
                        .icon_size(14.0)
                        .active(true)
                        .at(0.0, 2.0)
                        .width(half + 10.0)
                        .on_click(move || {
                            let _ = tx_add.send(Action::Save(save_kind));
                        })
                        .render(ctx);
                    Button::secondary("Zoned…")
                        .compact()
                        .lead(phosphor::GLOBE)
                        .icon_size(14.0)
                        .at(half + 10.0 + space::XS, 2.0)
                        .width((half - 10.0).max(70.0))
                        .on_click(move || {
                            let _ = tx_zoned.send(Action::NewZoned);
                        })
                        .render(ctx);
                });
            });
    }

    fn render_inspector_reminders(self: &Arc<Self>, ctx: &mut Ctx, inner_w: f32) {
        let theme = ctx.theme;
        let review = self.reminder_review.get_cloned();
        let tz = self.viewing_zone();

        InspectorSection::new("Due & History", inner_w)
            .show_divider(false)
            .show(ctx, |ctx| {
                free_box(ctx, inner_w, 20.0, |ctx| {
                    Label::new(format!(
                        "{} current · {} history",
                        review.upcoming, review.history
                    ))
                    .at(0.0, 2.0)
                    .size(type_size::XS)
                    .color(theme.text_secondary())
                    .render(ctx);
                });

                if review.items.is_empty() {
                    free_box(ctx, inner_w, 36.0, |ctx| {
                        Label::new("No active or recent reminders.")
                            .at(0.0, 4.0)
                            .size(type_size::XS)
                            .color(theme.text_secondary())
                            .render(ctx);
                    });
                    return;
                }

                let title_st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Medium,
                    color: theme.text_primary(),
                };
                for item in review.items.iter().take(6) {
                    let can_snooze = !item.history && item.snoozed_until.is_none() && item.slot.is_some();
                    let row_h = if can_snooze { 68.0 } else { 44.0 };
                    let title_disp = truncate_to_width(&item.title, &title_st, inner_w - 22.0);
                    let sub = item
                        .snoozed_until
                        .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                        .map(|until| {
                            format!(
                                "Snoozed until {}",
                                until.with_timezone(&tz).format("%H:%M")
                            )
                        })
                        .or_else(|| {
                            chrono::DateTime::from_timestamp(item.due, 0).map(|at| {
                                format!(
                                    "{} · {}",
                                    if item.history { "History" } else { "Current" },
                                    at.with_timezone(&tz).format("%b %d %H:%M")
                                )
                            })
                        })
                        .unwrap_or_default();
                    let ic = if item.history {
                        phosphor::CHECK_CIRCLE
                    } else if item.snoozed_until.is_some() {
                        phosphor::CLOCK
                    } else {
                        phosphor::BELL_RINGING
                    };
                    let ic_col = if item.history {
                        theme.text_tertiary()
                    } else {
                        theme.accent_fg()
                    };
                    let slot = item.slot;
                    let tx_sn = self.actions.clone();
                    free_box(ctx, inner_w, row_h, |ctx| {
                        let ic_st = TextStyle {
                            family: font::ICONS.into(),
                            size: 14.0,
                            weight: Weight::Regular,
                            color: ic_col,
                        };
                        let ic_s = ic.to_string();
                        let ic_m = Node::measure_text(&ic_s, &ic_st);
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, 3.0, ic_m.w, ic_m.h),
                            content: ic_s,
                            style: ic_st,
                        });
                        Label::new(title_disp)
                            .at(ic_m.w + space::XXS, 2.0)
                            .size(type_size::SM)
                            .weight(Weight::Medium)
                            .render(ctx);
                        Label::new(sub)
                            .at(ic_m.w + space::XXS, 20.0)
                            .size(type_size::XS)
                            .color(theme.text_secondary())
                            .render(ctx);
                        if can_snooze {
                            if let Some(slot) = slot {
                                Button::secondary("Snooze 10m")
                                    .compact()
                                    .lead(phosphor::CLOCK)
                                    .icon_size(14.0)
                                    .at(0.0, 38.0)
                                    .width(inner_w)
                                    .on_click(move || {
                                        let _ = tx_sn.send(Action::SnoozeReminder {
                                            slot,
                                            duration_secs: atrium_calendar::store::reminders::DEFAULT_SNOOZE_SECONDS,
                                        });
                                    })
                                    .render(ctx);
                            }
                        }
                        rect(
                            ctx,
                            0.0,
                            row_h - stroke::DEFAULT,
                            inner_w,
                            stroke::DEFAULT,
                            theme.border_default(),
                        );
                    });
                }

                if review.items.len() > 6 {
                    let tx_all = self.actions.clone();
                    free_box(ctx, inner_w, 30.0, |ctx| {
                        Button::ghost(format!("View all {} reminders…", review.items.len()))
                            .compact()
                            .at(0.0, 2.0)
                            .width(inner_w)
                            .on_click(move || {
                                let _ = tx_all.send(Action::ReminderPage(Some(0)));
                            })
                            .render(ctx);
                    });
                }
            });
    }

    fn agenda(&self, ctx: &mut Ctx, data: CalendarPage, area: Rect, insp_open: bool) {
        let theme = ctx.theme;
        let viewing_zone = data.viewing_zone;
        let shown = self.shown.get();
        let day = data.into_day();

        let pad = if area.w() >= 900.0 {
            space::LG
        } else {
            space::MD
        };
        let x0 = area.x() + pad;
        let cw = (area.w() - 2.0 * pad).max(200.0);
        let mut y = area.y() + space::SM;

        // ── Sub-header: day title + date jump + Find 45 min + Zoned ──
        let is_today = shown
            == chrono::Utc::now()
                .with_timezone(&viewing_zone)
                .date_naive();
        let day_title = if is_today {
            format!("Today · {}", shown.format("%A, %b %-d"))
        } else {
            shown.format("%A, %b %-d, %Y").to_string()
        };

        let find_w = 118.0;
        let zoned_w = 94.0;
        let go_w = 64.0;
        let date_w = 112.0;
        let tools_w = date_w + space::XXS + go_w + space::XS + find_w + space::XS + zoned_w;

        if cw >= tools_w + 210.0 {
            // Single clean horizontal row
            paint_heading(ctx, x0, y + 6.0, phosphor::CALENDAR_DOTS, &day_title);
            let mut tx = x0 + cw - zoned_w;
            self.control(
                ctx,
                Button::secondary("Zoned…")
                    .lead(phosphor::GLOBE)
                    .icon_size(14.0),
                tx,
                y,
                zoned_w,
                Action::NewZoned,
            );
            tx -= space::XS + find_w;
            self.control(
                ctx,
                Button::secondary(if self.finding.get() {
                    "Agenda"
                } else {
                    "Find 45 min"
                })
                .lead(phosphor::CLOCK)
                .icon_size(14.0)
                .active(self.finding.get()),
                tx,
                y,
                find_w,
                Action::Find,
            );
            tx -= space::XS + go_w;
            self.control(ctx, Button::secondary("Go"), tx, y, go_w, Action::Load);
            tx -= space::XXS + date_w;
            TextField::new(self.date.clone())
                .at(tx, y)
                .width(date_w)
                .render(ctx);
            y += 40.0;
        } else {
            // Stacked cleanly for narrow widths (e.g. 700 px or inspector open)
            paint_heading(ctx, x0, y, phosphor::CALENDAR_DOTS, &day_title);
            y += 28.0;
            let dw = date_w.min((cw - go_w - find_w - 2.0 * space::XS).max(88.0));
            TextField::new(self.date.clone())
                .at(x0, y)
                .width(dw)
                .render(ctx);
            self.control(
                ctx,
                Button::secondary("Go"),
                x0 + dw + space::XXS,
                y,
                go_w,
                Action::Load,
            );
            let fx = x0 + dw + space::XXS + go_w + space::XS;
            self.control(
                ctx,
                Button::secondary(if self.finding.get() {
                    "Agenda"
                } else {
                    "Find 45 min"
                })
                .lead(phosphor::CLOCK)
                .icon_size(14.0)
                .active(self.finding.get()),
                fx,
                y,
                find_w,
                Action::Find,
            );
            let zx = fx + find_w + space::XS;
            if zx + zoned_w <= x0 + cw + 1.0 {
                self.control(
                    ctx,
                    Button::secondary("Zoned…")
                        .lead(phosphor::GLOBE)
                        .icon_size(14.0),
                    zx,
                    y,
                    zoned_w,
                    Action::NewZoned,
                );
            }
            y += 40.0;
        }

        // ── Inline Quick-Add Bar (when Inspector is closed & not in Find mode) ──
        if !self.finding.get() && !insp_open {
            let wide_bar = cw >= 820.0;
            let bar_h = if wide_bar { 46.0 } else { 82.0 };
            let bar_r = Rect::new(x0, y, cw, bar_h);
            ctx.add(Node::Rect {
                rect: bar_r,
                fill: theme.border_default(),
                radius: radius::SM,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(
                    bar_r.x() + stroke::DEFAULT,
                    bar_r.y() + stroke::DEFAULT,
                    (bar_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    (bar_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill: theme.bg_surface(),
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            });

            let bx = bar_r.x() + space::XS;
            let bw = (bar_r.w() - 2.0 * space::XS).max(200.0);
            let r1_y = bar_r.y() + 7.0;
            let t_w = 72.0;
            if wide_bar {
                let b_add = 96.0;
                let b_wk = 92.0;
                let b_all = 88.0;
                let title_w = (bw - 2.0 * t_w - b_add - b_wk - b_all - 5.0 * space::XS).max(140.0);
                TextField::new(self.title.clone())
                    .placeholder("Quick add event title…")
                    .at(bx, r1_y)
                    .width(title_w)
                    .render(ctx);
                let mut cx = bx + title_w + space::XS;
                TextField::new(self.start.clone())
                    .at(cx, r1_y)
                    .width(t_w)
                    .render(ctx);
                cx += t_w + space::XS;
                TextField::new(self.end.clone())
                    .at(cx, r1_y)
                    .width(t_w)
                    .render(ctx);
                cx += t_w + space::XS;
                self.control(
                    ctx,
                    Button::secondary("Add event")
                        .lead(phosphor::PLUS)
                        .icon_size(14.0),
                    cx,
                    r1_y,
                    b_add,
                    Action::Save(Kind::Appointment),
                );
                cx += b_add + space::XS;
                self.control(
                    ctx,
                    Button::secondary("Weekly")
                        .lead(phosphor::REPEAT)
                        .icon_size(14.0),
                    cx,
                    r1_y,
                    b_wk,
                    Action::Save(Kind::Weekly),
                );
                cx += b_wk + space::XS;
                self.control(
                    ctx,
                    Button::secondary("All day"),
                    cx,
                    r1_y,
                    b_all,
                    Action::Save(Kind::AllDay),
                );
            } else {
                let title_w = (bw - 2.0 * t_w - 2.0 * space::XS).max(120.0);
                TextField::new(self.title.clone())
                    .placeholder("Quick add event title…")
                    .at(bx, r1_y)
                    .width(title_w)
                    .render(ctx);
                TextField::new(self.start.clone())
                    .at(bx + title_w + space::XS, r1_y)
                    .width(t_w)
                    .render(ctx);
                TextField::new(self.end.clone())
                    .at(bx + title_w + t_w + 2.0 * space::XS, r1_y)
                    .width(t_w)
                    .render(ctx);

                let r2_y = r1_y + 38.0;
                self.control(
                    ctx,
                    Button::secondary("Add event")
                        .lead(phosphor::PLUS)
                        .icon_size(14.0),
                    bx,
                    r2_y,
                    112.0,
                    Action::Save(Kind::Appointment),
                );
                self.control(
                    ctx,
                    Button::secondary("Add weekly")
                        .lead(phosphor::REPEAT)
                        .icon_size(14.0),
                    bx + 120.0,
                    r2_y,
                    118.0,
                    Action::Save(Kind::Weekly),
                );
                self.control(
                    ctx,
                    Button::secondary("Add all-day"),
                    bx + 246.0,
                    r2_y,
                    112.0,
                    Action::Save(Kind::AllDay),
                );
            }
            y += bar_h + space::SM;
        }

        // ── Agenda or Openings Section Caption ──
        let page = self.page.get();
        let mut rows = Vec::new();
        if self.finding.get() {
            Label::new(if day.entries.iter().any(|e| e.zone.is_some()) {
                format!("45-MINUTE OPENINGS (09:00–17:00) · {viewing_zone}")
            } else {
                "45-MINUTE OPENINGS (09:00–17:00)".to_owned()
            })
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
            for gap in day.openings(WORKDAY, 45).expect("constant valid window") {
                let span = Span {
                    start: gap.start,
                    end: gap.start + 45,
                };
                rows.push((
                    format!("{}–{}", clock(gap.start), clock(gap.end)),
                    format!("Open for {} minutes", gap.end - gap.start),
                    None::<&'static str>,
                    ("Hold 45 min", Action::Hold(span)),
                    None,
                ));
            }
        } else {
            Label::new(if day.entries.iter().any(|e| e.zone.is_some()) {
                format!("AGENDA · {viewing_zone}")
            } else {
                "AGENDA · LOCAL TIME".to_owned()
            })
            .at(x0, y)
            .size(type_size::XS)
            .weight(Weight::Semibold)
            .color(theme.text_secondary())
            .render(ctx);
            for e in day.entries {
                let badge = match e.kind {
                    Kind::Weekly | Kind::Occurrence { .. } => Some("Weekly"),
                    Kind::AllDay => Some("All day"),
                    Kind::Hold => Some("Private hold"),
                    Kind::Appointment => None,
                };
                let time_str = if e.kind == Kind::AllDay {
                    "All day".to_string()
                } else if let Some(source) = e.source {
                    source.clock_label()
                } else {
                    format!("{}–{}", clock(e.span.start), clock(e.span.end))
                };
                let series_action = e
                    .series_id()
                    .map(|_| Action::Edit(e.id, EditScope::WholeSeries));
                rows.push((
                    time_str,
                    e.title,
                    badge,
                    match e.kind {
                        Kind::Hold => ("Release", Action::Release(e.id)),
                        Kind::Weekly | Kind::Occurrence { .. } => {
                            ("Edit", Action::Edit(e.id, EditScope::ThisEvent))
                        }
                        _ => ("Edit", Action::Edit(e.id, EditScope::ThisEvent)),
                    },
                    series_action,
                ));
            }
        }
        y += 22.0;

        if rows.is_empty() {
            let empty_r = Rect::new(x0, y, cw, 64.0);
            paint_card(ctx, empty_r);
            Label::new(if self.finding.get() {
                "No 45-minute opening between 09:00 and 17:00."
            } else {
                "No events scheduled on this day. Press + Event or Ctrl+N to add one."
            })
            .at(empty_r.x() + space::MD, empty_r.y() + 24.0)
            .size(type_size::SM)
            .color(theme.text_secondary())
            .render(ctx);
            return;
        }

        // Responsive row height so all 6 rows fit cleanly above pagination at 600 px height
        let bottom_limit = area.y() + area.h() - 42.0;
        let avail_list_h = (bottom_limit - y).max(240.0);
        let row_step = (avail_list_h / PAGE as f32).clamp(40.0, 54.0);
        let row_h = (row_step - 6.0).max(34.0);

        let time_st = TextStyle {
            family: font::MONO.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: theme.text_secondary(),
        };
        let title_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: theme.text_primary(),
        };

        for (i, (time_col, title_col, badge, (action_label, action), series)) in
            rows.iter().skip(page * PAGE).take(PAGE).enumerate()
        {
            let abs_idx = page * PAGE + i;
            let ry = y + i as f32 * row_step;
            let row_r = Rect::new(x0, ry, cw, row_h);
            let selected = !self.finding.get() && self.selected_row.get() == Some(abs_idx);

            let edge = ctx.add(Node::Rect {
                rect: row_r,
                fill: if selected {
                    theme.accent_mark()
                } else {
                    theme.border_default()
                },
                radius: radius::SM,
            });
            let hov = ctx.is_hovered(edge);
            let base_fill = if selected {
                theme.accent_bg()
            } else {
                theme.bg_elevated()
            };
            ctx.tree.insert(
                Some(edge),
                Node::Rect {
                    rect: Rect::new(
                        row_r.x() + stroke::DEFAULT,
                        row_r.y() + stroke::DEFAULT,
                        (row_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                        (row_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                    ),
                    fill: if hov {
                        theme.state_hover().over(base_fill)
                    } else {
                        base_fill
                    },
                    radius: (radius::SM - stroke::DEFAULT).max(0.0),
                },
            );

            if selected {
                ctx.tree.insert(
                    Some(edge),
                    Node::Rect {
                        rect: Rect::new(row_r.x() + 2.0, row_r.y() + 5.0, 3.0, row_h - 10.0),
                        fill: theme.accent_mark(),
                        radius: 1.5,
                    },
                );
            }

            if !self.finding.get() {
                let sel_mut = self.selected_row.clone();
                let insp = self.inspector.clone();
                let sec_det = self.insp_sec_details.clone();
                ctx.on_click(edge, move || {
                    sel_mut.set(Some(abs_idx));
                    sec_det.set(false);
                    insp.select_tab(0);
                    insp.set_open(true);
                });
            }

            // Right-side action buttons
            let btn_h = 24.0;
            let btn_y = ry + (row_h - btn_h) * 0.5;
            let mut right_edge = row_r.x() + row_r.w() - space::XS;
            if let Some(series_action) = series {
                let sw = 92.0;
                right_edge -= sw;
                self.control(
                    ctx,
                    Button::secondary("Series…")
                        .compact()
                        .lead(phosphor::REPEAT)
                        .icon_size(14.0)
                        .height(btn_h),
                    right_edge,
                    btn_y,
                    sw,
                    *series_action,
                );
                right_edge -= space::XXS;
            }
            let act_w = if *action_label == "Hold 45 min" {
                104.0
            } else if *action_label == "Release" {
                84.0
            } else {
                72.0
            };
            right_edge -= act_w;
            self.control(
                ctx,
                Button::secondary(*action_label).compact().height(btn_h),
                right_edge,
                btn_y,
                act_w,
                *action,
            );

            // Time column (MONO)
            let time_x = row_r.x() + space::SM;
            let time_col_w = 104.0_f32.min((cw * 0.24).max(76.0));
            let time_disp = truncate_to_width(time_col, &time_st, time_col_w);
            let tm = Node::measure_text(&time_disp, &time_st);
            ctx.add(Node::Text {
                rect: Rect::new(time_x, ry + (row_h - tm.h) * 0.5, tm.w, tm.h),
                content: time_disp,
                style: TextStyle {
                    color: if selected {
                        theme.accent_fg()
                    } else {
                        theme.text_secondary()
                    },
                    ..time_st.clone()
                },
            });

            // Title + optional kind tag
            let title_x = time_x + time_col_w + space::XS;
            let max_title_w = (right_edge - space::XS - title_x).max(40.0);
            let full_title = match badge {
                Some(b) => format!("{title_col}  ·  {b}"),
                None => title_col.clone(),
            };
            let disp_title = truncate_to_width(&full_title, &title_st, max_title_w);
            let lm = Node::measure_text(&disp_title, &title_st);
            ctx.add(Node::Text {
                rect: Rect::new(title_x, ry + (row_h - lm.h) * 0.5, lm.w, lm.h),
                content: disp_title,
                style: TextStyle {
                    color: if selected {
                        theme.accent_fg()
                    } else {
                        theme.text_primary()
                    },
                    ..title_st.clone()
                },
            });
        }

        let nav_y = (area.y() + area.h() - 36.0).max(y + PAGE as f32 * row_step + 4.0);
        if page > 0 {
            self.control(
                ctx,
                Button::secondary("Previous")
                    .compact()
                    .lead(phosphor::CARET_LEFT)
                    .icon_size(14.0),
                x0,
                nav_y,
                104.0,
                Action::Page(page - 1),
            );
        }
        if (page + 1) * PAGE < rows.len() {
            self.control(
                ctx,
                Button::secondary("Next")
                    .compact()
                    .lead(phosphor::CARET_RIGHT)
                    .icon_size(14.0),
                x0 + 114.0,
                nav_y,
                96.0,
                Action::Page(page + 1),
            );
        }
    }
}

fn paint_meta_row(ctx: &mut Ctx, inner_w: f32, icon: char, text: &str, color: Color) {
    let ic_st = TextStyle {
        family: font::ICONS.into(),
        size: 14.0,
        weight: Weight::Regular,
        color,
    };
    let ic_s = icon.to_string();
    let ic_m = Node::measure_text(&ic_s, &ic_st);
    ctx.add(Node::Text {
        rect: Rect::new(0.0, (20.0 - ic_m.h) * 0.5, ic_m.w, ic_m.h),
        content: ic_s,
        style: ic_st,
    });
    let tx = ic_m.w + space::XXS;
    let lbl_st = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color,
    };
    let disp = truncate_to_width(text, &lbl_st, (inner_w - tx).max(20.0));
    let lm = Node::measure_text(&disp, &lbl_st);
    ctx.add(Node::Text {
        rect: Rect::new(tx, (20.0 - lm.h) * 0.5, lm.w, lm.h),
        content: disp,
        style: lbl_st,
    });
}

#[cfg(target_os = "freebsd")]
fn spawn_snooze_watcher(
    slots: Arc<std::sync::Mutex<std::collections::VecDeque<(u64, atrium_calendar::store::reminders::Slot)>>>,
    fasti_path: PathBuf,
    review_tx: mpsc::SyncSender<atrium_calendar::store::reminders::Review>,
) {
    std::thread::spawn(move || loop {
        match praeco::reminders::watch_snooze(&praeco::client::socket(), || {}) {
            Ok(Some(ev)) => {
                let slot = slots.lock().ok().and_then(|mut q| {
                    let pos = q.iter().position(|(id, _)| *id == ev.id)?;
                    q.remove(pos).map(|(_, s)| s)
                });
                if let Some(slot) = slot {
                    if let Ok(review) = atrium_calendar::wire::exchange::<
                        atrium_calendar::store::reminders::Review,
                    >(
                        &fasti_path,
                        &Request::SnoozeReminder {
                            slot,
                            duration_secs: i64::from(ev.duration_secs),
                        },
                    ) {
                        let _ = review_tx.try_send(review);
                    }
                }
            }
            Ok(None) => continue,
            Err(_) => std::thread::sleep(std::time::Duration::from_secs(2)),
        }
    });
}

#[cfg(not(target_os = "freebsd"))]
fn spawn_snooze_watcher(
    _slots: Arc<std::sync::Mutex<std::collections::VecDeque<(u64, atrium_calendar::store::reminders::Slot)>>>,
    _fasti_path: PathBuf,
    _review_tx: mpsc::SyncSender<atrium_calendar::store::reminders::Review>,
) {
}

#[cfg(target_os = "freebsd")]
fn deliver_live_reminder(
    poll: &atrium_calendar::store::reminders::Poll,
    slots_for_poll: &Arc<
        std::sync::Mutex<std::collections::VecDeque<(u64, atrium_calendar::store::reminders::Slot)>>,
    >,
) {
    if let Some(fresh) = &poll.fresh {
        if let Some(due_ms) = u64::try_from(fresh.due)
            .ok()
            .and_then(|d| d.checked_mul(1000))
        {
            // The private review already contains this receipt on every sink outcome.
            // Praeco enforces authoritative seat presence, quiet hours, and
            // lock-screen redaction before any live delivery.
            let post = praeco::proto::ReminderPost {
                due_ms,
                title: fresh.title.clone(),
                location: fresh.location.clone(),
                body: String::new(),
            };
            if let Ok((praeco::proto::status::OK, id)) =
                praeco::reminders::post_detail_with_id(&praeco::client::socket(), &post)
            {
                if id != 0 {
                    if let Ok(mut q) = slots_for_poll.lock() {
                        while q.len() >= 32 {
                            q.pop_front();
                        }
                        q.push_back((id, fresh.slot));
                    }
                }
            }
        }
    } else if let Some(due) = poll
        .fresh_due
        .and_then(|d| u64::try_from(d).ok())
        .and_then(|d| d.checked_mul(1000))
    {
        // The private review already contains this receipt on every sink outcome.
        let _ = praeco::reminders::post(&praeco::client::socket(), due);
    }
}

#[cfg(not(target_os = "freebsd"))]
fn deliver_live_reminder(
    _poll: &atrium_calendar::store::reminders::Poll,
    _slots_for_poll: &Arc<
        std::sync::Mutex<std::collections::VecDeque<(u64, atrium_calendar::store::reminders::Slot)>>,
    >,
) {
}

#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub fn run() -> io::Result<()> {
    let today = Local::now().date_naive();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let calendar_name = match args.as_slice() {
        [] => "Calendar".to_owned(),
        [flag, name]
            if flag == "--persona"
                && (name == "personal" || portcullis_peer::valid_person_persona(name)) =>
        {
            let mut name = name.clone();
            name[..1].make_ascii_uppercase();
            format!("{name} calendar")
        }
        _ => return Err(io::Error::other("Invalid Calendar launch arguments")),
    };
    let mut desc = WindowDesc::new(&calendar_name, SizeSpec::Fixed(DEFAULT_WIN_W, DEFAULT_WIN_H));
    desc.hints.min_size = Some((MIN_WIN_W, MIN_WIN_H));
    let mut win = Window::open(&desc)?;
    let dirty = Arc::new(AtomicBool::new(true));
    let (tx, rx) = mpsc::channel();
    let planner = Planner::new(calendar_name, today, dirty.clone(), tx.clone());
    planner.window_size.set((win.width, win.height));

    let mut app = App::new_with_flag(Root(planner.clone()), dirty);
    let socket = std::env::var_os("FASTI_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/atrium/sockets/calendar/calendar.sock".into());
    let (done, answers) = mpsc::channel();
    tx.send(Action::Today(None)).unwrap();
    let clock_path = socket.with_file_name("device-zone");
    let mut clock_name = std::fs::read_to_string(&clock_path).ok();
    let mut checked = std::time::Instant::now();
    let mut refresh_zone = false;
    type ReviewPoll = (
        usize,
        Option<atrium_calendar::store::meeting_changes::ChangeDetail>,
    );
    let (review_tx, review_rx) = mpsc::sync_channel(4);
    let (changes_tx, changes_rx) = mpsc::channel::<(Option<Uuid>, Result<ReviewPoll, String>)>();
    let (poll_changes, requests) = mpsc::sync_channel(1);
    let path = socket.clone();
    let delivered_slots = Arc::new(std::sync::Mutex::new(
        std::collections::VecDeque::<(u64, atrium_calendar::store::reminders::Slot)>::new(),
    ));
    spawn_snooze_watcher(delivered_slots.clone(), socket.clone(), review_tx.clone());
    let slots_for_poll = delivered_slots.clone();
    std::thread::spawn(move || {
        let mut token = None;
        while let Ok(selected) = requests.recv() {
            let next = atrium_calendar::wire::exchange::<atrium_calendar::store::reminders::Poll>(
                &path,
                &Request::PollReminders {
                    token: token.take(),
                },
            );
            if let Ok(poll) = next {
                token = Some(poll.token);
                deliver_live_reminder(&poll, &slots_for_poll);
                let _ = review_tx.try_send(poll.review);
            }
            let result = atrium_calendar::wire::exchange::<ReviewPoll>(
                &path,
                &Request::PollMeetingChanges { selected },
            );
            if changes_tx.send((selected, result)).is_err() {
                break;
            }
        }
    });
    let mut polling = false;
    let invitations = invitations::listen();
    let mut picker: Option<Picker> = None;
    let (parsed, previews) = mpsc::channel();

    loop {
        if matches!(
            planner.import.get_cloned(),
            None | Some(Screen::ReplyPrepared | Screen::InvitationProblem(_))
        ) && planner.editor.get_cloned().is_none()
            && planner.search.get_cloned().is_none()
            && !planner.settings.get()
            && !planner.waiting.get()
        {
            if let Some(day) = planner.data.get_cloned() {
                if let Ok(incoming) = invitations.try_recv() {
                    planner.import.set(Some(
                        match incoming.and_then(|i| i.review(&socket, day.revision)) {
                            Ok(sheet) => Screen::Invitation(sheet),
                            Err(e) => Screen::InvitationProblem(e),
                        },
                    ));
                }
            }
        }
        if let Some(result) = picker.as_mut().and_then(Picker::poll) {
            picker.take();
            match result {
                Ok(Some(file)) => {
                    planner.import.set(Some(Screen::Reading));
                    let tx = parsed.clone();
                    let path = socket.clone();
                    let revision = planner.data.get_cloned().unwrap().revision;
                    std::thread::spawn(move || {
                        let _ = tx.send(import::prepare(file, revision, &path));
                    });
                }
                Ok(None) => planner.import.set(None),
                Err(e) => planner.import.set(Some(Screen::Problem(e))),
            }
        }
        if let Ok(result) = previews.try_recv() {
            planner
                .import
                .set(Some(result.unwrap_or_else(Screen::Problem)));
        }
        while let Ok(review) = review_rx.try_recv() {
            if planner.reminder_review.get_cloned() != review {
                planner.reminder_review.set(review);
            }
        }
        let selected_review = || match planner.import.get_cloned() {
            Some(Screen::MeetingChange(change)) => Some(change.meeting_id),
            _ => None,
        };
        if let Ok((index, result)) = changes_rx.try_recv() {
            polling = false;
            if let Ok((count, detail)) = result {
                if let Some(mut data) = planner
                    .data
                    .get_cloned()
                    .filter(|d| d.meeting_changes != count)
                {
                    data.meeting_changes = count;
                    planner.data.set(Some(data));
                }
                if let Some(Screen::MeetingChange(shown)) = planner.import.get_cloned() {
                    if index == Some(shown.meeting_id) && detail.as_ref() != Some(&shown) {
                        planner.import.set(detail.map(Screen::MeetingChange));
                    }
                }
            }
        }
        if checked.elapsed() >= Duration::from_secs(2) {
            if !polling && planner.data.get_cloned().is_some() {
                polling = poll_changes.try_send(selected_review()).is_ok();
            }
            let current = std::fs::read_to_string(&clock_path).ok();
            refresh_zone |= current != clock_name;
            clock_name = current;
            checked = std::time::Instant::now();
        }
        if refresh_zone
            && planner.import.get_cloned().is_none()
            && !planner.waiting.get()
            && planner.editor.get_cloned().is_none()
            && planner.search.get_cloned().is_none()
            && !planner.settings.get()
        {
            refresh_zone = false;
            if let Some(data) = planner.data.get_cloned() {
                if data.pinned_zone.is_none() {
                    let was_today = data.date
                        == chrono::Utc::now()
                            .with_timezone(&data.viewing_zone)
                            .date_naive();
                    let _ = tx.send(if was_today {
                        Action::Today(Some(data.view))
                    } else {
                        Action::Resume
                    });
                }
            } else {
                let _ = tx.send(Action::Resume);
            }
        }
        while let Ok(action) = rx.try_recv() {
            if planner.waiting.get() {
                continue;
            }
            match action {
                Action::ChooseSkip(keep) => {
                    if let Some(Screen::Invitation(mut sheet)) = planner.import.get_cloned() {
                        sheet.choose_skip(keep);
                        planner.import.set(Some(Screen::Invitation(sheet)));
                    }
                }
                Action::InvitationPage(page) => {
                    if let Some(Screen::Invitation(mut sheet)) = planner.import.get_cloned() {
                        sheet.set_page(page);
                        planner.import.set(Some(Screen::Invitation(sheet)));
                    }
                }
                Action::ReplyInvitation(answer) => {
                    if let Some(Screen::Invitation(sheet)) = planner.import.get_cloned() {
                        planner.import.set(Some(match sheet.reply(&socket, answer) {
                            Ok(()) => Screen::ReplyPrepared,
                            Err(e) => Screen::InvitationProblem(e),
                        }));
                    }
                }
                Action::PickImport => {
                    match Picker::open(&mut win, args.get(1).map_or("personal", String::as_str)) {
                        Ok(p) => {
                            picker = Some(p);
                            planner.import.set(Some(Screen::Picking));
                        }
                        Err(e) => planner.import.set(Some(Screen::Problem(e))),
                    }
                }
                Action::CloseImport => {
                    if let Some(Screen::Ready { token, .. }) = planner.import.get_cloned() {
                        let path = socket.clone();
                        std::thread::spawn(move || {
                            let _ = atrium_calendar::wire::discard_import(&path, token);
                        });
                    }
                    planner.import.set(None);
                    let _ = tx.send(Action::Resume);
                }
                Action::ImportPage(next) => {
                    if let Some(Screen::Ready {
                        data,
                        revision,
                        token,
                        ..
                    }) = planner.import.get_cloned()
                    {
                        if next < data.rows.len() {
                            planner.import.set(Some(Screen::Ready {
                                data,
                                revision,
                                token,
                                offset: next,
                            }));
                        }
                    }
                }
                Action::Edit(id, scope) => {
                    if let Err(e) = planner.open_editor(id, scope) {
                        planner.status.set(e);
                    }
                }
                Action::NewZoned => {
                    if let Err(e) = planner.new_zoned() {
                        planner.status.set(e);
                    }
                }
                Action::ChooseFold(end, choice) => {
                    if let Some(mut edit) = planner.editor.get_cloned() {
                        edit.choose_fold(end, choice);
                        planner.editor.set(Some(edit));
                        planner.status.set(String::new());
                    }
                }
                Action::Review(stage) => {
                    if let Err(e) = planner.review(stage) {
                        planner.status.set(e);
                    }
                }
                Action::CloseEditor => {
                    planner.editor.set(None);
                    let _ = tx.send(Action::Resume);
                }
                Action::SearchPanel(open) => {
                    planner.search.set(open.then(|| SearchForm::new(&planner)));
                    planner.status.set(String::new());
                }
                Action::Find => {
                    planner.finding.set(!planner.finding.get());
                    planner.page.set(0);
                }
                Action::Settings(open) => {
                    if open {
                        planner
                            .zone_field
                            .set(TextEdit::new(planner.viewing_zone().name()));
                    }
                    planner.settings.set(open);
                    planner.status.set(String::new());
                }
                Action::ReminderPage(page) => planner.reminder_page.set(page),
                Action::Page(p) => planner.page.set(p),
                action => match planner.request(action) {
                    Ok(req) => {
                        planner.waiting.set(true);
                        let tx = done.clone();
                        let path = socket.clone();
                        std::thread::spawn(move || {
                            let reply = match req {
                                Request::Search {
                                    query,
                                    offset,
                                    revision,
                                } => atrium_calendar::wire::search(
                                    &path,
                                    query.clone(),
                                    offset,
                                    revision,
                                )
                                .map(|page| {
                                    Reply::Results(Results {
                                        query,
                                        offset,
                                        page,
                                    })
                                }),
                                Request::MeetingChange { .. } => {
                                    atrium_calendar::wire::exchange(&path, &req).map(Reply::Change)
                                }
                                Request::SnoozeReminder { .. } => {
                                    atrium_calendar::wire::exchange(&path, &req).map(Reply::Review)
                                }
                                req => page(&path, &req).map(Reply::Calendar),
                            };
                            let _ = tx.send((action, reply));
                        });
                    }
                    Err(e) => planner.status.set(e),
                },
            }
        }
        while let Ok((action, reply)) = answers.try_recv() {
            planner.waiting.set(false);
            match reply {
                Ok(Reply::Change(change)) => {
                    planner.import.set(Some(Screen::MeetingChange(change)))
                }
                Ok(Reply::Review(review)) => {
                    planner.reminder_review.set(review);
                    planner.status.set("Reminder snoozed".into());
                }
                Err(e) if matches!(action, Action::MeetingChange(_)) => {
                    planner.import.set(Some(Screen::InvitationProblem(e)))
                }
                Ok(Reply::Results(results)) => {
                    if let Some(mut form) = planner.search.get_cloned() {
                        form.results = Some(results);
                        planner.search.set(Some(form));
                    }
                    planner.status.set(String::new());
                }
                Ok(Reply::Calendar(data)) => {
                    planner.import.set(None);
                    let date = data.date;
                    if let Some(receipt) = data.undo {
                        let label = match action {
                            Action::ApplyInvitation { cancellation: true } => "Undo cancellation",
                            Action::ApplyInvitation { .. } => "Undo invitation change",
                            Action::SaveImport => "Undo import",
                            Action::Change(true) => "Undo deletion",
                            Action::Change(false) => "Undo edit",
                            Action::Hold(_) => "Undo hold",
                            Action::Release(_) => "Undo release",
                            _ => "Undo creation",
                        };
                        planner.undo.set(Some((receipt, label)));
                    } else if planner
                        .undo
                        .get()
                        .is_some_and(|(r, _)| r.revision != data.revision)
                        || matches!(action, Action::Undo(_))
                    {
                        planner.undo.set(None);
                    }
                    let selected = match action {
                        Action::OpenHit(id, ..) => data.entries.iter().position(|e| e.id == id),
                        _ => None,
                    };
                    planner.selected_row.set(selected);
                    planner.search.set(None);
                    planner.view.set(Some(data.view));
                    planner.view_tab.set(view_to_tab(data.view));
                    if matches!(
                        action,
                        Action::Undo(_)
                            | Action::ApplyInvitation { .. }
                            | Action::SaveImport
                            | Action::Today(_)
                            | Action::SetZone(_)
                            | Action::Resume
                            | Action::Load
                            | Action::Browse(..)
                            | Action::Change(_)
                            | Action::OpenHit(..)
                            | Action::CreateZoned(_)
                    ) {
                        planner.date.set(TextEdit::new(&date.to_string()));
                        planner.finding.set(false);
                    }
                    planner.settings.set(false);
                    planner.editor.set(None);
                    planner.shown.set(date);
                    planner.data.set(Some(data));
                    planner.page.set(selected.unwrap_or(0) / PAGE);
                    if matches!(action, Action::Save(_) | Action::CreateZoned(_)) {
                        planner.title.set(TextEdit::new(""));
                    }
                    planner.status.set(
                        match action {
                            Action::ApplyInvitation { cancellation: true } => {
                                "Cancellation applied on this device"
                            }
                            Action::ApplyInvitation {
                                cancellation: false,
                            } => "Invitation saved on this device",
                            Action::SaveImport => "Local copies saved",
                            Action::Undo(_) => "Change undone on this device",
                            Action::OpenHit(..) => "Selected search result",
                            Action::Change(true) => "Deleted on this device",
                            Action::Change(false) => "Changes saved on this device",
                            Action::SetReminder { enabled: true, .. } => {
                                "Reminder set for the saved start"
                            }
                            Action::SetReminder { enabled: false, .. } => "Reminder turned off",
                            Action::SetSeriesReminder { enabled: true, .. } => {
                                "Whole-series reminder enabled"
                            }
                            Action::SetSeriesReminder { enabled: false, .. } => {
                                "Whole-series reminder turned off"
                            }
                            Action::SetZone(_) => "Viewing time zone saved",
                            Action::SetOpening(_) => "Opening view saved",
                            Action::Hold(_) => "Held on this device",
                            Action::Release(_) => "Hold released",
                            Action::Save(_) | Action::CreateZoned(_) => "Event saved",
                            _ => "On this device",
                        }
                        .into(),
                    );
                }
                Err(e) if matches!(action, Action::ApplyInvitation { .. }) => {
                    planner.import.set(Some(Screen::InvitationProblem(e)))
                }
                Err(e) if matches!(action, Action::SaveImport) => {
                    planner.import.set(Some(Screen::Problem(e)))
                }
                Err(e) if matches!(action, Action::Search(_) | Action::OpenHit(..)) => {
                    if let Some(mut form) = planner.search.get_cloned() {
                        form.results = None;
                        planner.search.set(Some(form));
                    }
                    planner.status.set(e);
                }
                Err(e) if matches!(action, Action::SnoozeReminder { .. }) => {
                    planner.status.set(e);
                }
                Err(e) => {
                    if matches!(action, Action::Undo(_))
                        && e == atrium_calendar::store::UNDO_EXPIRED
                    {
                        planner.undo.set(None);
                    }
                    planner.data.set(None);
                    planner.settings.set(false);
                    planner.status.set(e);
                }
            }
        }
        let planner_ev = Arc::clone(&planner);
        let step = win.step_with(&mut app, Some(Duration::from_millis(80)), move |raw| {
            pergola::input::translate(raw).is_some_and(|pev| planner_ev.intercept_key(&pev))
        })?;
        if matches!(step, StepResult::Closed) {
            return Ok(());
        }
        if win.width > 0.0
            && win.height > 0.0
            && (win.width, win.height) != planner.window_size.get()
        {
            planner.window_size.set((win.width, win.height));
            win.paint(&mut app)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_chrome::{APP_MARK_RADIUS, APP_MARK_SIZE, CAPSULE_H};
    use pergola::{
        event::Modifiers,
        geom::{Point, Size},
        node::NodeTree,
        theme::Semantic,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::Ordering;

    fn sample_date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 4).unwrap()
    }

    fn sample_page(view: CalendarView) -> CalendarPage {
        let d = sample_date();
        let entries = vec![
            Entry {
                id: Uuid::new_v4(),
                date: d,
                title: "Design review".into(),
                span: Span { start: 540, end: 600 },
                kind: Kind::Weekly,
                excluded: Vec::new(),
                import_hash: None,
                invitation: None,
                zone: None,
                source: None,
            },
            Entry {
                id: Uuid::new_v4(),
                date: d,
                title: "Lunch with team".into(),
                span: Span { start: 720, end: 780 },
                kind: Kind::Appointment,
                excluded: Vec::new(),
                import_hash: None,
                invitation: None,
                zone: None,
                source: None,
            },
            Entry {
                id: Uuid::new_v4(),
                date: d,
                title: "Offsite prep".into(),
                span: Span { start: 0, end: 1440 },
                kind: Kind::AllDay,
                excluded: Vec::new(),
                import_hash: None,
                invitation: None,
                zone: None,
                source: None,
            },
        ];
        CalendarPage {
            meeting_changes: 2,
            reminders: Vec::new(),
            series_reminders: Vec::new(),
            muted_series_slots: Vec::new(),
            undo: None,
            date: d,
            pinned_zone: None,
            viewing_zone: chrono_tz::UTC,
            clock_gap: None,
            revision: 7,
            entries,
            view,
            opening_view: CalendarView::Today,
            series: BTreeMap::new(),
        }
    }

    fn make_test_app(
        view: CalendarView,
    ) -> (Arc<Planner>, App<Root>, Arc<AtomicBool>, mpsc::Receiver<Action>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let d = sample_date();
        let planner = Planner::new("Work calendar".into(), d, dirty.clone(), tx);
        planner.view.set(Some(view));
        planner.view_tab.set(view_to_tab(view));
        planner.data.set(Some(sample_page(view)));
        planner.status.set("On this device".into());
        let app = App::new_with_flag(Root(planner.clone()), dirty.clone());
        (planner, app, dirty, rx)
    }

    fn approx_color(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() < 0.005
            && (a.g - b.g).abs() < 0.005
            && (a.b - b.b).abs() < 0.005
            && (a.a - b.a).abs() < 0.005
    }

    fn count_accent_fill_nodes(tree: &NodeTree, theme: Semantic) -> usize {
        let accent = theme.accent_fill();
        tree.iter()
            .filter(|(_, n)| match n {
                Node::Rect { fill, rect, .. } => {
                    rect.w() > 0.0 && rect.h() > 0.0 && approx_color(*fill, accent)
                }
                _ => false,
            })
            .count()
    }

    fn assert_atlas_budget(tree: &NodeTree, context: &str) {
        let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
        for (_, node) in tree.iter() {
            if let Node::Text { style, content, .. } = node {
                let sz_q = (style.size * 10.0).round() as i32;
                match style.family.as_str() {
                    font::ICONS => {
                        assert!(
                            matches!(sz_q, 140 | 160 | 200),
                            "{context}: ICONS text {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    font::SANS => {
                        assert!(
                            matches!(sz_q, 110 | 130 | 150),
                            "{context}: SANS text {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    font::MONO => {
                        assert_eq!(
                            sz_q, 130,
                            "{context}: MONO text {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    other => panic!("{context}: unexpected font family {other:?}"),
                }
                pages.insert((style.family.clone(), sz_q));
            }
        }
        assert!(
            pages.len() <= 7,
            "{context}: exceeded 7 font atlas pages: {pages:?}"
        );
    }

    fn click(app: &mut App<Root>, x: f32, y: f32) {
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    #[test]
    fn header_capsule_zero_overlap_and_accent_budget_at_1280_and_700() {
        let (planner, mut app, _, _) = make_test_app(CalendarView::Today);

        for view in CalendarView::ALL {
            planner.view.set(Some(view));
            planner.view_tab.set(view_to_tab(view));
            planner.data.set(Some(sample_page(view)));
            for &(w, h) in &[(1280.0_f32, 720.0_f32), (700.0_f32, 600.0_f32)] {
                planner.window_size.set((w, h));
                app.set_viewport(Size::new(w, h));
                app.set_theme(Semantic::LIGHT);
                app.tick();

                let t = Semantic::LIGHT;
                let ctx_name = format!("view={view:?} {w}x{h}");
                assert_atlas_budget(app.tree(), &ctx_name);

                // Strictly <= 1 solid accent_fill CTA (+ Event) across Today, Week, Month!
                let accent_fills = count_accent_fill_nodes(app.tree(), t);
                assert!(
                    accent_fills <= 1,
                    "{ctx_name}: expected <= 1 accent_fill CTA, found {accent_fills}"
                );
                assert_eq!(
                    accent_fills, 1,
                    "{ctx_name}: expected single + Event accent_fill CTA"
                );

                // Persistent chrome + scene stays well under 600 ops.
                let node_count = app.tree().iter().count();
                assert!(
                    node_count < 600,
                    "{ctx_name}: scene op count {node_count} must be < 600"
                );

                // Verify AppMark 22x22 and HeaderBar 38 px.
                assert!(app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Rect { rect, fill, radius: r }
                        if (rect.w() - APP_MARK_SIZE).abs() < 0.5
                            && (rect.h() - APP_MARK_SIZE).abs() < 0.5
                            && (*r - APP_MARK_RADIUS).abs() < 0.1
                            && approx_color(*fill, t.brand_border())
                )));

                // Verify Stone Capsule track centered at 1280 and zero overlap at both 1280 & 700.
                // Width > 120 px distinguishes the 3-tab Stone Capsule from the 104 px Search… pill.
                let capsule = app
                    .tree()
                    .iter()
                    .find_map(|(_, n)| match n {
                        Node::Rect { rect, fill, radius: r }
                            if rect.y() < HEADER_BAR_H
                                && (rect.h() - CAPSULE_H).abs() < 0.5
                                && rect.w() > 120.0
                                && (*r - radius::SM).abs() < 0.1
                                && approx_color(*fill, t.border_default()) =>
                        {
                            Some(*rect)
                        }
                        _ => None,
                    })
                    .expect("HeaderBar CapsuleTabs track");

                let cap_center = capsule.x() + capsule.w() * 0.5;
                if w >= 1280.0 {
                    assert!(
                        (cap_center - w * 0.5).abs() <= 1.5,
                        "{ctx_name}: capsule center {cap_center} must be centered at {}",
                        w * 0.5
                    );
                }

                // Check header-only items do not horizontally overlap the capsule.
                let mut left_max_x = 0.0_f32;
                let mut right_min_x = w;
                for (_, n) in app.tree().iter() {
                    let r = match n {
                        Node::Rect { rect, fill, .. } if fill.a > 0.001 => *rect,
                        Node::Text { rect, style, .. } if style.color.a > 0.001 => *rect,
                        _ => continue,
                    };
                    if r.y() >= HEADER_BAR_H - 1.0 || r.w() >= w - 1.0 {
                        continue;
                    }
                    if r.x() >= capsule.x() - 0.5
                        && (r.x() + r.w()) <= capsule.x() + capsule.w() + 0.5
                    {
                        continue;
                    }
                    if r.x() + r.w() * 0.5 < cap_center {
                        left_max_x = left_max_x.max(r.x() + r.w());
                    } else {
                        right_min_x = right_min_x.min(r.x());
                    }
                }
                assert!(
                    left_max_x + 3.5 <= capsule.x(),
                    "{ctx_name}: left cluster ({left_max_x}) overlapped capsule ({})",
                    capsule.x()
                );
                assert!(
                    capsule.x() + capsule.w() + 3.5 <= right_min_x,
                    "{ctx_name}: capsule right ({}) overlapped right cluster ({right_min_x})",
                    capsule.x() + capsule.w()
                );
            }
        }
    }

    #[test]
    fn light_dark_flip_and_status_bar_render_cleanly() {
        let (planner, mut app, _, _) = make_test_app(CalendarView::Today);
        planner.window_size.set((1280.0, 720.0));
        app.set_viewport(Size::new(1280.0, 720.0));

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            app.set_theme(theme);
            app.tick();
            assert_atlas_budget(app.tree(), "Light/Dark flip");
            assert_eq!(count_accent_fill_nodes(app.tree(), theme), 1);

            // Verify StatusBar surface rect at bottom 28 px.
            assert!(app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Rect { rect, fill, .. }
                    if (rect.y() - (720.0 - STATUS_BAR_H)).abs() < 0.5
                        && (rect.h() - STATUS_BAR_H).abs() < 0.5
                        && (rect.w() - 1280.0).abs() < 0.5
                        && approx_color(*fill, theme.bg_surface())
            )));
            // Verify timezone readout & status text appear in StatusBar.
            assert!(app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, rect, .. }
                    if rect.y() >= 720.0 - STATUS_BAR_H && content.contains("UTC")
            )));
            assert!(app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, rect, .. }
                    if rect.y() >= 720.0 - STATUS_BAR_H && content.contains("On this device")
            )));
        }
    }

    #[test]
    fn inspector_shell_and_dirty_flag_wiring() {
        let (planner, mut app, dirty, _rx) = make_test_app(CalendarView::Today);
        planner.window_size.set((1280.0, 720.0));
        app.set_viewport(Size::new(1280.0, 720.0));
        app.tick();
        assert!(!dirty.load(Ordering::Acquire), "dirty cleared after tick");

        // Toggle Inspector via Ctrl+Alt+I -> sets dirty and opens 264 px pane.
        let ctrl_alt_i = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers {
                ctrl: true,
                alt: true,
                shift: false,
                meta: false,
            },
            chars: "i".into(),
        };
        assert!(planner.intercept_key(&ctrl_alt_i));
        assert!(planner.inspector.is_open());
        assert!(dirty.load(Ordering::Acquire), "Inspector toggle must mark dirty");
        app.tick();

        assert_atlas_budget(app.tree(), "Inspector Event tab");
        assert!(
            app.tree().iter().count() < 600,
            "Scene with open Inspector must stay < 600 ops"
        );
        assert!(
            count_accent_fill_nodes(app.tree(), Semantic::LIGHT) <= 1,
            "Inspector must not add a second accent_fill CTA"
        );
        // Verify 264 px Inspector surface rect.
        assert!(app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Rect { rect, fill, .. }
                if (rect.x() - (1280.0 - INSPECTOR_W)).abs() < 0.5
                    && (rect.w() - INSPECTOR_W).abs() < 0.5
                    && approx_color(*fill, Semantic::LIGHT.bg_surface())
        )));

        // Switch to Reminders tab -> marks dirty and renders Reminders section.
        planner.inspector.select_tab(1);
        assert!(dirty.load(Ordering::Acquire));
        app.tick();
        assert!(app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, .. } if content.contains("DUE & HISTORY")
        )));
    }

    #[test]
    fn command_palette_shortcut_navigation_and_execution() {
        let (planner, mut app, dirty, rx) = make_test_app(CalendarView::Today);
        planner.window_size.set((1280.0, 720.0));
        app.set_viewport(Size::new(1280.0, 720.0));
        app.tick();

        // Ctrl+Shift+P opens Command Palette and marks dirty.
        let trigger = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers {
                ctrl: true,
                shift: true,
                alt: false,
                meta: false,
            },
            chars: "P".into(),
        };
        assert!(planner.intercept_key(&trigger));
        assert!(planner.palette.is_open());
        assert!(dirty.load(Ordering::Acquire));
        app.tick();
        assert_atlas_budget(app.tree(), "CommandPalette open");

        // Down arrow moves selection while palette is open (intercepted before TextField).
        let down = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Down,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        assert!(planner.intercept_key(&down));
        assert_eq!(planner.palette.selected.get(), 1);

        // Filter to "Week" and press Enter to switch to Week view.
        planner.palette.query.set(TextEdit::new("Week"));
        planner.palette.selected.set(0);
        let enter = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Enter,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        assert!(planner.intercept_key(&enter));
        assert!(!planner.palette.is_open());
        assert!(matches!(rx.try_recv(), Ok(Action::Browse(CalendarView::Week, _))));
    }

    #[test]
    fn subviews_respect_single_cta_and_responsive_sizes() {
        let (planner, mut app, _, rx) = make_test_app(CalendarView::Today);
        planner.window_size.set((700.0, 600.0));
        app.set_viewport(Size::new(700.0, 600.0));

        // Settings view (uses Segmented, 1 CTA in HeaderBar)
        planner.settings.set(true);
        app.tick();
        assert!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT) <= 1);
        assert_atlas_budget(app.tree(), "Settings 700x600");
        planner.settings.set(false);

        // Search view (HeaderBar omits + Event so Search button is the sole accent_fill CTA)
        planner.search.set(Some(SearchForm::new(&planner)));
        app.tick();
        assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 1);
        assert_atlas_budget(app.tree(), "Search 700x600");
        planner.search.set(None);

        // Editor view (HeaderBar omits + Event so Save changes is the sole accent_fill CTA)
        let first_id = planner.data.get_cloned().unwrap().entries[0].id;
        planner
            .open_editor(first_id, EditScope::ThisEvent)
            .expect("open editor");
        app.tick();
        assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 1);
        assert_atlas_budget(app.tree(), "Editor 700x600");

        // ReviewDelete uses destructive button (0 accent_fill)
        planner.review(Stage::ReviewDelete).expect("review delete");
        app.tick();
        assert!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT) <= 1);
        assert_atlas_budget(app.tree(), "Editor ReviewDelete 700x600");

        // New zoned meeting editor
        planner.editor.set(None);
        planner.new_zoned().expect("new zoned");
        app.tick();
        assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 1);
        assert_atlas_budget(app.tree(), "Editor Zoned 700x600");
        planner.editor.set(None);

        // Import screens (Existing, Problem, Ready)
        planner.import.set(Some(Screen::Existing(sample_date())));
        app.tick();
        assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 1);
        assert_atlas_budget(app.tree(), "Import Existing 700x600");

        planner.import.set(Some(Screen::Ready {
            data: Arc::new(atrium_calendar::import::Candidates {
                rows: sample_page(CalendarView::Today).entries,
                omitted_details: true,
            }),
            token: Uuid::new_v4(),
            revision: 7,
            offset: 0,
        }));
        app.tick();
        assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 1);
        assert_atlas_budget(app.tree(), "Import Ready 700x600");
        planner.import.set(None);

        // Clicking capsule tab on main view updates view_tab and emits Browse(Month).
        planner.window_size.set((1280.0, 720.0));
        app.set_viewport(Size::new(1280.0, 720.0));
        app.tick();
        let month_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.y() < HEADER_BAR_H && content == "Month" =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Month tab text");
        click(
            &mut app,
            month_r.x() + month_r.w() * 0.5,
            month_r.y() + month_r.h() * 0.5,
        );
        assert_eq!(planner.view_tab.get(), 2);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Browse(CalendarView::Month, _))
        ));
    }

    #[test]
    fn shortcuts_and_duration_stepper_work_cleanly() {
        let (planner, mut app, _, rx) = make_test_app(CalendarView::Today);
        planner.window_size.set((1280.0, 720.0));
        app.set_viewport(Size::new(1280.0, 720.0));
        app.tick();

        // Ctrl+F -> SearchPanel(true)
        let ctrl_f = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers {
                ctrl: true,
                alt: false,
                shift: false,
                meta: false,
            },
            chars: "f".into(),
        };
        assert!(planner.intercept_key(&ctrl_f));
        assert!(matches!(rx.try_recv(), Ok(Action::SearchPanel(true))));

        // Ctrl+N -> opens Quick Add in Inspector Event tab
        let ctrl_n = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers {
                ctrl: true,
                alt: false,
                shift: false,
                meta: false,
            },
            chars: "n".into(),
        };
        assert!(planner.intercept_key(&ctrl_n));
        assert!(planner.inspector.is_open());
        assert_eq!(planner.inspector.active_tab.get(), 0);

        // Duration stepper sync updates End time from Start (09:00 + 45m = 09:45)
        planner.sync_end_from_duration(45.0);
        assert_eq!(planner.end.get_cloned().text(), "09:45");

        // Reminders review rendering in both Inspector and full page
        let mut review = atrium_calendar::store::reminders::Review::default();
        review.upcoming = 1;
        review.items.push(atrium_calendar::store::reminders::ReviewItem {
            due: 1_796_378_400,
            title: "Design review".into(),
            history: false,
            snoozed_until: None,
            slot: None,
        });
        planner.reminder_review.set(review);
        planner.inspector.select_tab(1);
        app.tick();
        assert_atlas_budget(app.tree(), "Inspector Reminders with items");
        assert!(app.tree().iter().count() < 600);

        planner.reminder_page.set(Some(0));
        app.tick();
        assert_atlas_budget(app.tree(), "Reminders full page");
        assert!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT) <= 1);
    }
}
