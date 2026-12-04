//! Mode 2 — 15-Second Trusted GPU Trial Confirmation Sheet
//! (`atrium-oobe --gpu-trial [--driver NAME] [--state PATH] [--demo]`).
//!
//! Implements `docs/spec/conditor.md` §4.3 and
//! `docs/design/atrium-visual-language.md` §14.4 & §15:
//! - Compositor-marked, **non-themeable** trusted dialog (`520×260` or centered
//!   card when hosted on a larger surface; ignores `AppearanceChanged`).
//! - `AppMark(MONITOR, "Display Check")` + `"Keep Accelerated Graphics (<driver>)?"`.
//! - Live 15-second countdown `ProgressBar` + `"Reverting to Safe Graphics in Ns…"`.
//! - Single primary `Button::primary("Keep Accelerated Graphics")` calling
//!   `ostiarius::gpu_trial::confirm_trial` (exit code `0`).
//! - Secondary `Button::secondary("Revert to Safe Graphics")`, `Esc`, window
//!   close, or countdown reaching `0` calling `revert_trial(...)` (exit code `2`).

use std::io;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_chrome::{truncate_to_width, AppMark, APP_MARK_SIZE};
use fresco_client::Connection;
use fresco_protocol::{WindowHints, WmRole};
use ostiarius::gpu_trial::{
    is_valid_driver_token, GpuTrialLatch, GpuTrialState, CONFIRM_TIMEOUT_SECS,
};
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::input::translate;
use pergola::node::Node;
use pergola::text::{install_measurer, WireMeasurer};
use pergola::theme::{font, radius, space, stroke, type_size, Semantic, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::phosphor;
use pergola::window::{SizeSpec, StepResult, Window, WindowDesc};
use pergola::{App, Button, Mutable, ProgressBar, TextStyle};

/// Default sheet width in logical points.
pub const SHEET_W: u32 = 560;
/// Default sheet height in logical points.
pub const SHEET_H: u32 = 260;
/// Total countdown duration in milliseconds (`15_000 ms`).
pub const COUNTDOWN_TOTAL_MS: u64 = CONFIRM_TIMEOUT_SECS * 1000;

/// Process exit code when the user confirms accelerated graphics.
pub const EXIT_CONFIRMED: i32 = 0;
/// Process exit code on operational error.
pub const EXIT_ERROR: i32 = 1;
/// Process exit code when the trial is reverted (button, `Esc`, close, or timeout).
pub const EXIT_REVERTED: i32 = 2;

/// Final outcome of the 15-second GPU trial sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuTrialOutcome {
    Confirmed,
    Reverted,
}

impl GpuTrialOutcome {
    pub fn exit_code(self) -> i32 {
        match self {
            GpuTrialOutcome::Confirmed => EXIT_CONFIRMED,
            GpuTrialOutcome::Reverted => EXIT_REVERTED,
        }
    }
}

/// Backend seam so production persists to `/var/db/atrium/gpu-trial.state`
/// while `--demo` and unit tests run in-memory cleanly.
pub trait GpuTrialBackend: Send + Sync {
    fn confirm(&self) -> Result<(), String>;
    fn revert(&self, reason: &str) -> Result<(), String>;
}

/// Production backend writing atomically to `GpuTrialLatch`.
pub struct LatchGpuTrialBackend {
    latch: GpuTrialLatch,
}

impl LatchGpuTrialBackend {
    pub fn new(path: PathBuf) -> Self {
        Self {
            latch: GpuTrialLatch::new(path),
        }
    }
}

impl GpuTrialBackend for LatchGpuTrialBackend {
    fn confirm(&self) -> Result<(), String> {
        self.latch.confirm_trial().map(|_| ()).map_err(|e| e.to_string())
    }

    fn revert(&self, reason: &str) -> Result<(), String> {
        self.latch
            .revert_trial(reason)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// In-memory recording backend for `--demo` and headless unit tests.
#[derive(Default)]
pub struct DemoGpuTrialBackend {
    actions: Mutex<Vec<String>>,
}

impl DemoGpuTrialBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn actions(&self) -> Vec<String> {
        self.actions
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl GpuTrialBackend for DemoGpuTrialBackend {
    fn confirm(&self) -> Result<(), String> {
        if let Ok(mut g) = self.actions.lock() {
            g.push("confirm".to_string());
        }
        Ok(())
    }

    fn revert(&self, reason: &str) -> Result<(), String> {
        if let Ok(mut g) = self.actions.lock() {
            g.push(format!("revert:{reason}"));
        }
        Ok(())
    }
}

/// Resolve the driver name to display on the sheet: explicit `--driver` wins,
/// otherwise reads the `Pending` / `Armed` / `Confirmed` driver from the latch
/// file, failing closed to `"native_gpu"`.
pub fn resolve_driver_label(explicit: Option<&str>, state_path: &std::path::Path) -> String {
    if let Some(d) = explicit {
        if is_valid_driver_token(d) {
            return d.to_string();
        }
    }
    let latch = GpuTrialLatch::new(state_path);
    match latch.read() {
        Ok(GpuTrialState::Pending { driver })
        | Ok(GpuTrialState::Armed { driver })
        | Ok(GpuTrialState::Confirmed { driver })
        | Ok(GpuTrialState::Reverted { driver, .. })
            if is_valid_driver_token(&driver) =>
        {
            driver
        }
        _ => "native_gpu".to_string(),
    }
}

/// Shared state controller for [`GpuTrialSheetView`].
#[derive(Clone)]
pub struct GpuTrialController {
    pub driver: String,
    pub viewport_w: Mutable<f32>,
    pub viewport_h: Mutable<f32>,
    pub remaining_ms: Mutable<u64>,
    pub outcome: Mutable<Option<GpuTrialOutcome>>,
    pub error_note: Mutable<String>,
    backend: Arc<dyn GpuTrialBackend>,
}

impl GpuTrialController {
    pub fn new(
        driver: impl Into<String>,
        backend: Arc<dyn GpuTrialBackend>,
        dirty: Arc<AtomicBool>,
    ) -> Self {
        let raw_driver = driver.into();
        let safe_driver = if is_valid_driver_token(&raw_driver) {
            raw_driver
        } else {
            "native_gpu".to_string()
        };
        Self {
            driver: safe_driver,
            viewport_w: Mutable::with_dirty(SHEET_W as f32, Arc::clone(&dirty)),
            viewport_h: Mutable::with_dirty(SHEET_H as f32, Arc::clone(&dirty)),
            remaining_ms: Mutable::with_dirty(COUNTDOWN_TOTAL_MS, Arc::clone(&dirty)),
            outcome: Mutable::with_dirty(None, Arc::clone(&dirty)),
            error_note: Mutable::with_dirty(String::new(), dirty),
            backend,
        }
    }

    /// Remaining whole seconds rounded up (`15..=0`).
    pub fn remaining_secs(&self) -> u64 {
        let ms = self.remaining_ms.get();
        if ms == 0 {
            0
        } else {
            ms.div_ceil(1000).min(CONFIRM_TIMEOUT_SECS)
        }
    }

    /// Progress fraction (`1.0` at 15 s down to `0.0` at 0 s).
    pub fn progress_fraction(&self) -> f32 {
        (self.remaining_ms.get() as f32 / COUNTDOWN_TOTAL_MS as f32).clamp(0.0, 1.0)
    }

    /// Confirm the active GPU trial (`Pending -> Confirmed`).
    pub fn confirm(&self) {
        if self.outcome.get().is_some() {
            return;
        }
        match self.backend.confirm() {
            Ok(()) => {
                self.error_note.set(String::new());
                self.outcome.set(Some(GpuTrialOutcome::Confirmed));
            }
            Err(e) => {
                self.error_note.set(format!("Could not confirm trial: {e}"));
            }
        }
    }

    /// Revert the active GPU trial (`-> Reverted`) with `reason`.
    pub fn revert(&self, reason: &str) {
        if self.outcome.get().is_some() {
            return;
        }
        if let Err(e) = self.backend.revert(reason) {
            self.error_note.set(format!("Revert state warning: {e}"));
        }
        self.remaining_ms.set(0);
        self.outcome.set(Some(GpuTrialOutcome::Reverted));
    }

    /// Advance the 15-second countdown by `elapsed_ms`. When it reaches `0`,
    /// automatically reverts with `"user reverted / timed out"`.
    pub fn advance_countdown(&self, elapsed_ms: u64) {
        if self.outcome.get().is_some() {
            return;
        }
        let next = COUNTDOWN_TOTAL_MS.saturating_sub(elapsed_ms);
        if next != self.remaining_ms.get() {
            self.remaining_ms.set(next);
        }
        if next == 0 {
            self.revert("user reverted / timed out");
        }
    }

    /// Handle a Pergola event at the controller level (`Esc` always reverts).
    pub fn handle_key_event(&self, ev: &Event) -> bool {
        if let Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Escape,
            ..
        } = ev
        {
            self.revert("user reverted / timed out");
            return true;
        }
        false
    }
}

/// Geometry of the sheet's primary and secondary buttons (exported for hit-testing).
#[derive(Debug, Clone, Copy)]
pub struct SheetButtonRects {
    pub revert: Rect,
    pub keep: Rect,
}

/// Compute the centered card rect and action button rects for a viewport.
pub fn sheet_layout(win_w: f32, win_h: f32) -> (Rect, SheetButtonRects) {
    let card_w = (SHEET_W as f32).min(win_w.max(SHEET_W as f32));
    let card_h = (SHEET_H as f32).min(win_h.max(SHEET_H as f32));
    let card_x = ((win_w - card_w) * 0.5).max(0.0).floor();
    let card_y = ((win_h - card_h) * 0.5).max(0.0).floor();
    let card = Rect::new(card_x, card_y, card_w, card_h);

    let pad = space::LG; // 24 px (§14.2 Dialog / sheet)
    let inner_right = card_x + card_w - pad;
    let btn_h = 32.0;
    let btn_y = card_y + card_h - pad - btn_h;
    let keep_w = 232.0;
    let revert_w = 210.0;
    let keep_x = inner_right - keep_w;
    let revert_x = keep_x - space::SM - revert_w;

    let buttons = SheetButtonRects {
        revert: Rect::new(revert_x, btn_y, revert_w, btn_h),
        keep: Rect::new(keep_x, btn_y, keep_w, btn_h),
    };
    (card, buttons)
}

/// Trusted 15-second GPU trial confirmation sheet view (`docs/spec/conditor.md` §4.3).
#[derive(Clone)]
pub struct GpuTrialSheetView {
    pub ctrl: GpuTrialController,
}

impl GpuTrialSheetView {
    pub fn new(ctrl: GpuTrialController) -> Self {
        Self { ctrl }
    }
}

impl View for GpuTrialSheetView {
    fn render(&self, ctx: &mut Ctx) {
        // Trusted §14.4 / §15 surface: non-themeable (always renders with Atrium's
        // fixed trusted Light palette regardless of desktop appearance settings).
        let t = Semantic::LIGHT;
        let win_w = self.ctrl.viewport_w.get();
        let win_h = self.ctrl.viewport_h.get();
        let (card, btns) = sheet_layout(win_w, win_h);

        // If hosted on a larger surface than 520×260, paint trusted bg_window() behind.
        if win_w > card.w() + 0.5 || win_h > card.h() + 0.5 {
            ctx.add(Node::Rect {
                rect: Rect::new(0.0, 0.0, win_w, win_h),
                fill: t.bg_window(),
                radius: 0.0,
            });
        }

        // Elevated stone dialog surface (1 px border_strong + bg_elevated, radius::LG).
        ctx.add(Node::Rect {
            rect: card,
            fill: t.border_strong(),
            radius: radius::LG,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                card.x() + stroke::DEFAULT,
                card.y() + stroke::DEFAULT,
                card.w() - 2.0 * stroke::DEFAULT,
                card.h() - 2.0 * stroke::DEFAULT,
            ),
            fill: t.bg_elevated(),
            radius: (radius::LG - stroke::DEFAULT).max(0.0),
        });

        let pad = space::LG; // 24 px
        let inner_x = card.x() + pad;
        let inner_w = card.w() - 2.0 * pad;
        let mut y = card.y() + pad;

        // Header: AppMark(MONITOR, "Display Check") + prompt title (15 pt Semibold).
        AppMark::new(phosphor::MONITOR, "Display Check").render_at(ctx, inner_x, y);

        let title_x = inner_x + APP_MARK_SIZE + space::SM;
        let title_max_w = (inner_x + inner_w - title_x).max(40.0);
        let raw_title = format!("Keep Accelerated Graphics ({})?", self.ctrl.driver);
        let title_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::MD,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let title = truncate_to_width(&raw_title, &title_style, title_max_w);
        let title_m = Node::measure_text(&title, &title_style);
        ctx.add(Node::Text {
            rect: Rect::new(
                title_x,
                y + (APP_MARK_SIZE - title_m.h) * 0.5,
                title_m.w,
                title_m.h,
            ),
            content: title,
            style: title_style,
        });

        y += APP_MARK_SIZE + space::SM;

        // Body copy (13 pt Regular, two short lines).
        let body_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        for line in [
            "Confirm that the display looks crisp and responsive.",
            "If you do not confirm, Atrium automatically restores Safe Graphics.",
        ] {
            let m = Node::measure_text(line, &body_style);
            ctx.add(Node::Text {
                rect: Rect::new(inner_x, y, m.w, m.h),
                content: line.into(),
                style: body_style.clone(),
            });
            y += m.h + space::XXS;
        }

        y += space::SM;

        // Live countdown line + ProgressBar.
        let secs = self.ctrl.remaining_secs();
        let countdown_text = match self.ctrl.outcome.get() {
            Some(GpuTrialOutcome::Confirmed) => "Accelerated Graphics confirmed.".to_string(),
            Some(GpuTrialOutcome::Reverted) => "Reverting to Safe Graphics…".to_string(),
            None => format!("Reverting to Safe Graphics in {secs}s…"),
        };
        let cd_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: t.text_primary(),
        };
        let cd_m = Node::measure_text(&countdown_text, &cd_style);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, cd_m.w, cd_m.h),
            content: countdown_text,
            style: cd_style,
        });

        y += cd_m.h + space::XS;
        ProgressBar::new(self.ctrl.progress_fraction(), inner_w)
            .at(inner_x, y)
            .render(ctx);

        y += 4.0 + space::XS;

        // Optional error/hint caption (11 pt XS).
        let err = self.ctrl.error_note.get_cloned();
        let (note_text, note_color) = if err.is_empty() {
            (
                "Press Esc to revert immediately.".to_string(),
                t.text_tertiary(),
            )
        } else {
            (err, t.danger_fg())
        };
        let note_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: note_color,
        };
        let note_m = Node::measure_text(&note_text, &note_style);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, note_m.w, note_m.h),
            content: note_text,
            style: note_style,
        });

        // Divider above action footer.
        let div_y = btns.keep.y() - space::MD;
        ctx.add(Node::Rect {
            rect: Rect::new(inner_x, div_y, inner_w, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        // Action footer: Secondary Revert, then single Primary Keep CTA (last, bottom-right).
        let decided = self.ctrl.outcome.get().is_some();

        let ctrl_revert = self.ctrl.clone();
        Button::secondary("Revert to Safe Graphics")
            .at(btns.revert.x(), btns.revert.y())
            .width(btns.revert.w())
            .height(btns.revert.h())
            .enabled(!decided)
            .on_click(move || ctrl_revert.revert("user reverted / timed out"))
            .render(ctx);

        let ctrl_keep = self.ctrl.clone();
        Button::primary("Keep Accelerated Graphics")
            .at(btns.keep.x(), btns.keep.y())
            .width(btns.keep.w())
            .height(btns.keep.h())
            .enabled(!decided)
            .on_click(move || ctrl_keep.confirm())
            .render(ctx);
    }
}

/// Build a headless Pergola [`App`] for [`GpuTrialSheetView`] (used by live runner and tests).
pub fn build_gpu_trial_app(
    driver: impl Into<String>,
    backend: Arc<dyn GpuTrialBackend>,
) -> (App<GpuTrialSheetView>, GpuTrialController) {
    let dirty = Arc::new(AtomicBool::new(true));
    let ctrl = GpuTrialController::new(driver, backend, Arc::clone(&dirty));
    let view = GpuTrialSheetView::new(ctrl.clone());
    let mut app = App::new_with_flag(view, dirty);
    // Lock trusted surface to fixed non-themeable Light palette (§14.4 & §15).
    app.set_theme(Semantic::LIGHT);
    (app, ctrl)
}

/// Open a non-themeable OOBE Pergola [`Window`] with real [`WireMeasurer`]
/// metrics (`$FRESCO_SOCK` / `$FRESCO_SOCKET` / default socket) and 3× 250 ms
/// retry backoff.
pub(crate) fn open_oobe_window(desc: &WindowDesc) -> io::Result<Window> {
    const TRIES: u32 = 3;
    let mut attempt = 1;
    let mut win = loop {
        let res = match std::env::var("FRESCO_SOCK") {
            Ok(sock) => Connection::connect(&sock).and_then(|conn| {
                if let Ok(m) = WireMeasurer::connect(&sock) {
                    install_measurer(Box::new(m));
                }
                Window::open_on(conn, desc)
            }),
            Err(_) => Window::open(desc),
        };
        match res {
            Ok(w) => break w,
            Err(_) if attempt < TRIES => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(e),
        }
    };
    // Trusted §14.4 / §15 surface: ignore desktop appearance changes.
    win.follow_appearance(false);
    Ok(win)
}

/// Run the live 15-second trusted GPU trial sheet on `frescod`.
///
/// Returns `Ok(GpuTrialOutcome::Confirmed)` (exit 0) or
/// `Ok(GpuTrialOutcome::Reverted)` (exit 2).
pub fn run_gpu_trial_sheet(
    driver: Option<&str>,
    state_path: &std::path::Path,
    demo: bool,
) -> io::Result<GpuTrialOutcome> {
    let driver_label = if demo && driver.is_none() {
        "atrium_gpu_amd".to_string()
    } else {
        resolve_driver_label(driver, state_path)
    };
    let backend: Arc<dyn GpuTrialBackend> = if demo {
        Arc::new(DemoGpuTrialBackend::new())
    } else {
        Arc::new(LatchGpuTrialBackend::new(state_path.to_path_buf()))
    };

    let size_spec = if demo {
        SizeSpec::FullScreen
    } else {
        SizeSpec::Fixed(SHEET_W, SHEET_H)
    };
    let mut desc = WindowDesc::new("Display Check", size_spec);
    desc.hints = WindowHints {
        modal: !demo,
        server_decorations: Some(false),
        min_size: if demo { None } else { Some((SHEET_W, SHEET_H)) },
        max_size: if demo { None } else { Some((SHEET_W, SHEET_H)) },
        role: Some(if demo { WmRole::Background } else { WmRole::Dialog }),
        ..WindowHints::default()
    };
    let mut win = open_oobe_window(&desc)?;
    let (mut app, ctrl) = build_gpu_trial_app(driver_label, backend);
    ctrl.viewport_w.set(win.width);
    ctrl.viewport_h.set(win.height);
    let win_id = win.id();

    win.paint(&mut app)?;

    let started = Instant::now();
    // Bounded event loop: wakes every 250 ms to tick the 15 s countdown and exits
    // as soon as confirmed, reverted, Esc, close, or timeout completes.
    while ctrl.outcome.get().is_none() {
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        ctrl.advance_countdown(elapsed_ms);
        if ctrl.outcome.get().is_some() {
            win.paint(&mut app)?;
            break;
        }

        let ctrl_ev = ctrl.clone();
        match win.step_with(&mut app, Some(Duration::from_millis(250)), |ev| match ev {
            fresco_client::Event::Key {
                window_id,
                hid_usage: 0x29,
                pressed: true,
                ..
            } if *window_id == win_id => {
                ctrl_ev.revert("user reverted / timed out");
                true
            }
            // §14.4 & §15: trusted surface is non-themeable; consume Appearance events.
            fresco_client::Event::Appearance(_) => true,
            fresco_client::Event::Key { window_id, .. } if *window_id == win_id => {
                translate(ev).is_some_and(|pev| ctrl_ev.handle_key_event(&pev))
            }
            _ => false,
        })? {
            StepResult::Closed => {
                ctrl.revert("user reverted / timed out");
                break;
            }
            StepResult::Event(_) | StepResult::Timeout => {}
        }

        if (ctrl.viewport_w.get() - win.width).abs() > 0.5
            || (ctrl.viewport_h.get() - win.height).abs() > 0.5
        {
            ctrl.viewport_w.set(win.width);
            ctrl.viewport_h.set(win.height);
        }

        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        ctrl.advance_countdown(elapsed_ms);
        win.paint(&mut app)?;
    }

    Ok(ctrl.outcome.get().unwrap_or(GpuTrialOutcome::Reverted))
}

/// Errors returned by [`arm_gpu_trial`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuTrialArmError {
    InvalidDriver(String),
    Io(String),
}

impl core::fmt::Display for GpuTrialArmError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            GpuTrialArmError::InvalidDriver(msg) | GpuTrialArmError::Io(msg) => {
                f.write_str(msg)
            }
        }
    }
}

impl std::error::Error for GpuTrialArmError {}

/// Validate `driver` (rejecting invalid tokens and `"none"` before touching any
/// file) and atomically persist `state = "armed"` to `state_path` via
/// [`GpuTrialLatch::arm_trial`].
pub fn arm_gpu_trial(
    state_path: &std::path::Path,
    driver: &str,
) -> Result<String, GpuTrialArmError> {
    if !is_valid_driver_token(driver) || driver == "none" {
        return Err(GpuTrialArmError::InvalidDriver(format!(
            "invalid --driver token {driver:?}"
        )));
    }
    GpuTrialLatch::new(state_path)
        .arm_trial(driver)
        .map_err(|e| GpuTrialArmError::Io(e.to_string()))?;
    Ok(format!("gpu_trial=armed driver={driver}"))
}
