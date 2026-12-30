//! Atrium Signature Fullscreen Wizard Shell (`1024×768` & `1280×720` responsive)
//! and all 7 step views (`docs/spec/conditor.md` §7).

pub mod steps;

use atrium_chrome::{
    truncate_to_width, AppMark, HeaderBar, QuickAction, StatusBar, StepRail, HEADER_BAR_H,
    STATUS_BAR_H,
};
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::{Axis, Rect};
use pergola::layout::FlexStyle;
use pergola::node::{Node, TextStyle};
use pergola::theme::{font, radius, space, stroke, type_size, Mode, Semantic, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::{phosphor, Button, ScrollView};
use pergola::Color;

use crate::state::{HostAction, WizardState, WizardStep};

/// Left `StepRail` width (`188 px` per Wave 3 Track 3A spec).
pub const WIZARD_RAIL_W: f32 = 188.0;
/// Action footer height (`52 px`).
pub const FOOTER_H: f32 = 52.0;
/// What frescod keeps for its own marks at the top of a screen without a bar, in points.
pub const COMPOSITOR_STRIP_H: f32 = 24.0;
/// Outer corner radius of the elevated Romanesque stone wizard card (`12 px`).
pub const CARD_RADIUS: f32 = 12.0;
/// Maximum readable content column width inside the scrollable right pane.
pub const MAX_STAGE_CONTENT_W: f32 = 760.0;

#[inline]
pub(crate) fn tint_over(fg: Color, alpha: f32, base: Color) -> Color {
    fg.with_alpha(alpha).over(base)
}

#[inline]
pub(crate) fn draw_text(
    ctx: &mut Ctx,
    x: f32,
    y: f32,
    max_w: f32,
    text: &str,
    family: &str,
    size: f32,
    weight: Weight,
    color: Color,
) -> f32 {
    let style = TextStyle {
        family: family.into(),
        size,
        weight,
        color,
    };
    let disp = truncate_to_width(text, &style, max_w.max(1.0));
    let m = Node::measure_text(&disp, &style);
    ctx.add(Node::Text {
        rect: Rect::new(x, y, m.w, m.h),
        content: disp,
        style,
    });
    m.h
}

#[inline]
pub(crate) fn draw_icon(
    ctx: &mut Ctx,
    x: f32,
    y: f32,
    glyph: char,
    size: f32,
    color: Color,
) -> (f32, f32) {
    let style = TextStyle {
        family: font::ICONS.into(),
        size,
        weight: Weight::Regular,
        color,
    };
    let s = glyph.to_string();
    let m = Node::measure_text(&s, &style);
    ctx.add(Node::Text {
        rect: Rect::new(x, y, m.w, m.h),
        content: s,
        style,
    });
    (m.w, m.h)
}

#[inline]
pub(crate) fn draw_card_frame(
    ctx: &mut Ctx,
    r: Rect,
    border: Color,
    fill: Color,
    rad: f32,
) {
    ctx.add(Node::Rect {
        rect: r,
        fill: border,
        radius: rad,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(
            r.x() + stroke::DEFAULT,
            r.y() + stroke::DEFAULT,
            (r.w() - 2.0 * stroke::DEFAULT).max(0.0),
            (r.h() - 2.0 * stroke::DEFAULT).max(0.0),
        ),
        fill,
        radius: (rad - stroke::DEFAULT).max(0.0),
    });
}

#[inline]
pub(crate) fn draw_status_pill(
    ctx: &mut Ctx,
    right_x: f32,
    y: f32,
    icon: char,
    label: &str,
    fg: Color,
    bg: Color,
) -> f32 {
    let ic_st = TextStyle {
        family: font::ICONS.into(),
        size: 14.0,
        weight: Weight::Regular,
        color: fg,
    };
    let lb_st = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Semibold,
        color: fg,
    };
    let ic_s = icon.to_string();
    let im = Node::measure_text(&ic_s, &ic_st);
    let lm = Node::measure_text(label, &lb_st);
    let h = 22.0;
    let w = (space::XS + im.w + space::XXS + lm.w + space::XS).ceil();
    let x = right_x - w;
    ctx.add(Node::Rect {
        rect: Rect::new(x, y, w, h),
        fill: bg,
        radius: radius::PILL,
    });
    ctx.add(Node::Text {
        rect: Rect::new(x + space::XS, y + (h - im.h) * 0.5, im.w, im.h),
        content: ic_s,
        style: ic_st,
    });
    ctx.add(Node::Text {
        rect: Rect::new(
            x + space::XS + im.w + space::XXS,
            y + (h - lm.h) * 0.5,
            lm.w,
            lm.h,
        ),
        content: label.to_string(),
        style: lb_st,
    });
    x
}

/// Top-level Pergola [`View`] for the Conditor graphical installer.
#[derive(Clone)]
pub struct WizardView {
    pub state: WizardState,
}

impl WizardView {
    pub fn new(state: WizardState) -> Self {
        Self { state }
    }

    /// Global keyboard shortcut handler wired into `Window::step_with`.
    /// Returns `true` when the key event was consumed by the wizard shell.
    pub fn handle_global_key(&self, ev: &Event) -> bool {
        self.state.record_key_event(ev);
        let Event::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers,
            ..
        } = ev
        else {
            return false;
        };

        // Alt+Left goes Back (when unlocked).
        if modifiers.alt && *key == Key::Left {
            self.state.go_back();
            return true;
        }
        // Alt+Right advances if allowed.
        if modifiers.alt && *key == Key::Right {
            let cur = self.state.current_step();
            if cur != WizardStep::Review && cur != WizardStep::Installing && cur != WizardStep::Complete {
                self.state.go_next();
                return true;
            }
        }
        // Escape steps back on non-destructive steps when no dropdown is open.
        if *key == Key::Escape {
            let any_menu_open = self.state.language_menu.get().open
                || self.state.keymap_menu.get().open
                || self.state.timezone_menu.get().open;
            if !any_menu_open {
                let cur = self.state.current_step();
                if matches!(cur, WizardStep::Hardware | WizardStep::Disks | WizardStep::Account | WizardStep::Review) {
                    self.state.go_back();
                    return true;
                }
            }
        }
        false
    }

    fn card_rect(&self, vw: f32, vh: f32, try_live: bool) -> (Rect, f32) {
        if try_live {
            (Rect::new(0.0, 0.0, vw, vh), 0.0)
        } else {
            let margin = if vh <= 720.0 { 10.0 } else { 14.0 };
            let cw = (vw - 2.0 * margin).clamp(320.0, 1220.0);
            // Without a desktop's bar, frescod keeps the top of the screen for itself.
            let ch = (vh - COMPOSITOR_STRIP_H - 2.0 * margin).clamp(240.0, 740.0);
            let cx = ((vw - cw) * 0.5).floor();
            let cy = ((vh - ch) * 0.5).floor().max(COMPOSITOR_STRIP_H + margin);
            (Rect::new(cx, cy, cw, ch), CARD_RADIUS)
        }
    }

    fn render_footer(&self, ctx: &mut Ctx, rect: Rect, step: WizardStep) {
        let t = ctx.theme;
        // Footer surface (`bg_elevated`) + 1 px top hairline (`border_default`).
        ctx.add(Node::Rect {
            rect,
            fill: t.bg_elevated(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(rect.x(), rect.y(), rect.w(), stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        let btn_h = 32.0;
        let btn_y = rect.y() + (rect.h() - btn_h) * 0.5;
        let mut lx = rect.x() + space::MD;
        let rx = rect.x() + rect.w() - space::MD;

        // Left footer actions
        match step {
            WizardStep::Welcome if self.state.installer_only.get() => {}
            WizardStep::Welcome => {
                let st_live = self.state.clone();
                let try_w = 136.0;
                Button::secondary("Try Atrium Live")
                    .lead(phosphor::DESKTOP)
                    .icon_size(14.0)
                    .at(lx, btn_y)
                    .width(try_w)
                    .height(btn_h)
                    .tooltip("Launch ephemeral Forum desktop with floating installer")
                    .on_click(move || {
                        st_live.try_live_mode.set(true);
                        st_live.push_action(HostAction::TryAtriumLive);
                    })
                    .render(ctx);
                lx += try_w + space::XS;

                let st_tui = self.state.clone();
                let tui_w = 108.0;
                Button::secondary("Text Mode")
                    .lead(phosphor::TERMINAL_WINDOW)
                    .icon_size(14.0)
                    .at(lx, btn_y)
                    .width(tui_w)
                    .height(btn_h)
                    .tooltip("Switch to console/serial installer client")
                    .on_click(move || {
                        st_tui.push_action(HostAction::SwitchToTextMode);
                    })
                    .render(ctx);
                lx += tui_w + space::SM;
            }
            WizardStep::Hardware | WizardStep::Disks | WizardStep::Account | WizardStep::Review => {
                let st_back = self.state.clone();
                let back_w = 88.0;
                Button::secondary("Back")
                    .lead(phosphor::ARROW_LEFT)
                    .icon_size(14.0)
                    .at(lx, btn_y)
                    .width(back_w)
                    .height(btn_h)
                    .on_click(move || st_back.go_back())
                    .render(ctx);
                lx += back_w + space::SM;
            }
            WizardStep::Installing => {
                let ist = self.state.install_state.get_cloned();
                match ist {
                    conditor_proto::InstallState::Running => {
                        let st_cancel = self.state.clone();
                        let cw = 128.0;
                        Button::secondary("Cancel Install")
                            .at(lx, btn_y)
                            .width(cw)
                            .height(btn_h)
                            .on_click(move || st_cancel.request_cancel_install())
                            .render(ctx);
                        lx += cw + space::SM;
                    }
                    conditor_proto::InstallState::Failed(_)
                    | conditor_proto::InstallState::Cancelled => {
                        let st_diag = self.state.clone();
                        let dw = 166.0;
                        Button::secondary("Save Diagnostics Log")
                            .lead(phosphor::FLOPPY_DISK)
                            .icon_size(14.0)
                            .at(lx, btn_y)
                            .width(dw)
                            .height(btn_h)
                            .on_click(move || {
                                let _ = st_diag.save_diagnostics_log();
                            })
                            .render(ctx);
                        lx += dw + space::XS;

                        let st_retry = self.state.clone();
                        let rw = 114.0;
                        Button::secondary("Review Plan")
                            .lead(phosphor::ARROW_LEFT)
                            .icon_size(14.0)
                            .at(lx, btn_y)
                            .width(rw)
                            .height(btn_h)
                            .on_click(move || st_retry.go_to_step(WizardStep::Review))
                            .render(ctx);
                        lx += rw + space::SM;
                    }
                    _ => {}
                }
            }
            WizardStep::Complete if self.state.installer_only.get() => {}
            WizardStep::Complete => {
                let st_live = self.state.clone();
                let live_w = 178.0;
                Button::secondary("Continue in Live Session")
                    .at(lx, btn_y)
                    .width(live_w)
                    .height(btn_h)
                    .on_click(move || st_live.push_action(HostAction::ContinueLiveSession))
                    .render(ctx);
                lx += live_w + space::SM;
            }
        }

        // Right footer CTA — STRICTLY <= 1 solid accent_fill CTA per step!
        let mut right_limit = rx;
        match step {
            WizardStep::Welcome
            | WizardStep::Hardware
            | WizardStep::Disks
            | WizardStep::Account => {
                let can_next = self.state.can_advance_from(step);
                let label = if step == WizardStep::Account {
                    "Review Plan"
                } else {
                    "Continue"
                };
                let cta_w = 124.0;
                let st_next = self.state.clone();
                Button::primary(label)
                    .lead(phosphor::ARROW_RIGHT)
                    .icon_size(14.0)
                    .at(rx - cta_w, btn_y)
                    .width(cta_w)
                    .height(btn_h)
                    .enabled(can_next)
                    .on_click(move || st_next.go_next())
                    .render(ctx);
                right_limit = rx - cta_w - space::SM;
            }
            WizardStep::Review => {
                // Destructive primary button uses `danger_fill` (0 `accent_fill` CTAs on Step 5)
                // and remains disabled until exact `validation.required_confirmation` is typed.
                let ready = self.state.confirmation_matches();
                let cta_w = 192.0;
                let st_arm = self.state.clone();
                Button::destructive("Erase & Install Atrium")
                    .lead(phosphor::WARNING_OCTAGON)
                    .icon_size(14.0)
                    .at(rx - cta_w, btn_y)
                    .width(cta_w)
                    .height(btn_h)
                    .enabled(ready)
                    .on_click(move || {
                        let _ = st_arm.arm_and_start_install();
                    })
                    .render(ctx);
                right_limit = rx - cta_w - space::SM;
            }
            WizardStep::Installing => {
                let ist = self.state.install_state.get_cloned();
                if !self.state.installer_only.get()
                    && matches!(
                        ist,
                        conditor_proto::InstallState::Failed(_)
                            | conditor_proto::InstallState::Cancelled
                    )
                {
                    let live_w = 166.0;
                    let st_exit = self.state.clone();
                    Button::secondary("Continue in Live Session")
                        .at(rx - live_w, btn_y)
                        .width(live_w)
                        .height(btn_h)
                        .on_click(move || st_exit.push_action(HostAction::ContinueLiveSession))
                        .render(ctx);
                    right_limit = rx - live_w - space::SM;
                }
            }
            WizardStep::Complete => {
                let cta_w = 136.0;
                let st_reb = self.state.clone();
                let confirmed = self.state.recovery_key_confirmed();
                Button::primary("Restart Now")
                    .lead(phosphor::POWER)
                    .icon_size(14.0)
                    .at(rx - cta_w, btn_y)
                    .width(cta_w)
                    .height(btn_h)
                    .enabled(confirmed)
                    .on_click(move || st_reb.request_reboot(true))
                    .render(ctx);
                right_limit = rx - cta_w - space::SM;
            }
        }

        // Center inline hint (only if space permits)
        let hint_w = right_limit - lx;
        if hint_w > 120.0 {
            let hint = match step {
                WizardStep::Welcome => "100% offline install · Safe Graphics active".to_string(),
                WizardStep::Hardware => self.state.matched_gpu_summary(),
                WizardStep::Disks => {
                    if let Some(v) = self.state.validation.get_cloned() {
                        if v.valid {
                            format!("Validated · root label {}", v.root_gpt_label)
                        } else {
                            v.errors
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "Select a valid target layout".into())
                        }
                    } else {
                        "Select an eligible target disk".into()
                    }
                }
                WizardStep::Account => {
                    let errs = self.state.account_validation_errors();
                    if let Some(first) = errs.first() {
                        first.clone()
                    } else {
                        "Passcode & RecoveryKeyCard run on first boot".into()
                    }
                }
                WizardStep::Review => {
                    if let Some(err) = self.state.arm_error.get_cloned() {
                        err
                    } else if self.state.confirmation_matches() {
                        "Confirmation matched — ready to arm installation".into()
                    } else if let Some(v) = self.state.validation.get_cloned() {
                        format!("Type '{}' to unlock installation", v.required_confirmation)
                    } else {
                        "Fix plan errors before installing".into()
                    }
                }
                WizardStep::Installing => self.state.install_message.get_cloned(),
                WizardStep::Complete => self
                    .state
                    .reboot_notice
                    .get_cloned()
                    .unwrap_or_else(|| "First boot will launch atrium-oobe".into()),
            };
            let hint_color = match step {
                WizardStep::Review if self.state.arm_error.get_cloned().is_some() => t.danger_fg(),
                WizardStep::Account if !self.state.account_validation_errors().is_empty() => {
                    t.danger_fg()
                }
                WizardStep::Disks
                    if self
                        .state
                        .validation
                        .get_cloned()
                        .is_some_and(|v| !v.valid) =>
                {
                    t.danger_fg()
                }
                _ => t.text_tertiary(),
            };
            let st = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Regular,
                color: hint_color,
            };
            let disp = truncate_to_width(&hint, &st, hint_w);
            let m = Node::measure_text(&disp, &st);
            ctx.add(Node::Text {
                rect: Rect::new(lx, rect.y() + (rect.h() - m.h) * 0.5, m.w, m.h),
                content: disp,
                style: st,
            });
        }
    }
}

impl View for WizardView {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t: Semantic = ctx.theme;
        let (vw, vh) = self.state.viewport.get();
        let try_live = self.state.try_live_mode.get();
        let step = self.state.current_step();

        // 1. Full-bleed §14.4 deep-teal backdrop (`t.bg_window()`).
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, vw, vh),
            fill: t.bg_window(),
            radius: 0.0,
        });

        // 2. Centered elevated Romanesque stone wizard card (`bg_elevated`, `1 px border_default`, `radius = 12`).
        let (card_r, card_rad) = self.card_rect(vw, vh, try_live);
        draw_card_frame(ctx, card_r, t.border_default(), t.bg_elevated(), card_rad);

        let ix = card_r.x() + stroke::DEFAULT;
        let iy = card_r.y() + stroke::DEFAULT;
        let iw = (card_r.w() - 2.0 * stroke::DEFAULT).max(1.0);
        let ih = (card_r.h() - 2.0 * stroke::DEFAULT).max(1.0);

        // 3. HeaderBar (`38 px`, AppMark + live title + optional [Theme] hidden in Try Live mode).
        let mut header = HeaderBar::new(iw)
            .at(ix, iy)
            .app_mark(AppMark::new(phosphor::DOWNLOAD_SIMPLE, "Install Atrium"))
            .title(format!("Install Atrium — {}", step.rail_label()), false);

        if !try_live {
            let is_dark = t.mode == Mode::Dark;
            let st_theme = self.state.clone();
            header = header.right_action(QuickAction::new(
                "Theme",
                if is_dark { phosphor::SUN } else { phosphor::MOON },
                if is_dark {
                    "Switch to Light appearance"
                } else {
                    "Switch to Dark appearance"
                },
                move || {
                    let next = match st_theme.theme_mode.get() {
                        Mode::Light => Mode::Dark,
                        Mode::Dark => Mode::Light,
                    };
                    st_theme.theme_mode.set(next);
                    st_theme.push_action(HostAction::ToggleTheme);
                },
            ));
        }

        let log_open = self.state.log_drawer_open.get();
        let st_log = self.state.clone();
        header = header.right_action(
            QuickAction::new(
                "Log",
                phosphor::TERMINAL_WINDOW,
                "Toggle installer log drawer",
                move || {
                    st_log.log_drawer_open.set(!st_log.log_drawer_open.get());
                },
            )
            .active(log_open),
        );

        let st_power = self.state.clone();
        let power_enabled = !self.state.rail_state.is_locked();
        let only = self.state.installer_only.get();
        header = header.right_action(
            QuickAction::new(
                "Power",
                phosphor::POWER,
                if only { "Restart the computer" } else { "Exit to live session" },
                move || {
                    if only {
                        st_power.request_reboot(true);
                    } else {
                        st_power.push_action(HostAction::ContinueLiveSession);
                    }
                },
            )
            .enabled(power_enabled),
        );
        header.render(ctx);

        // 4. Body geometry between HeaderBar and Action Footer + StatusBar.
        let body_y = iy + HEADER_BAR_H;
        let status_y = iy + ih - STATUS_BAR_H;
        let footer_y = status_y - FOOTER_H;
        let body_h = (footer_y - body_y).max(60.0);

        // 5. Left StepRail (`188 px`, Pending/Active/Completed/Warning/Locked).
        let rail_items = self.state.step_items();
        let st_rail = self.state.clone();
        StepRail::new(
            self.state.rail_state.clone(),
            Rect::new(ix, body_y, WIZARD_RAIL_W, body_h),
            rail_items,
        )
        .header("Setup")
        .locked(self.state.rail_state.is_locked())
        .on_select(move |idx| {
            st_rail.go_to_step(WizardStep::from_index(idx));
        })
        .render(ctx);

        // 6. Scrollable right content pane (`ScrollView` + `FlexStyle { free: true }`).
        let stage_x = ix + WIZARD_RAIL_W;
        let stage_w = (iw - WIZARD_RAIL_W).max(200.0);
        let stage_rect = Rect::new(stage_x, body_y, stage_w, body_h);
        let state_for_stage = self.state.clone();

        let content = Draw(move |ctx: &mut Ctx| {
            let root = ctx.push(Node::stack(
                Axis::Vertical,
                Rect::new(0.0, 0.0, stage_w, body_h),
                0.0,
            ));
            ctx.set_flex(
                root,
                FlexStyle {
                    free: true,
                    ..FlexStyle::default()
                },
            );

            let pad_x = space::LG;
            let avail_w = (stage_w - 2.0 * pad_x).max(200.0);
            let content_w = avail_w.min(MAX_STAGE_CONTENT_W);
            let cx = ((stage_w - content_w) * 0.5).floor().max(pad_x);
            let mut y = space::MD;

            // Step header: title (15 pt Semibold SANS) + subtitle (13 pt Regular SANS)
            let th = draw_text(
                ctx,
                cx,
                y,
                content_w,
                step.page_title(),
                font::SANS,
                type_size::MD,
                Weight::Semibold,
                ctx.theme.text_primary(),
            );
            y += th + space::XXS;

            let sh = draw_text(
                ctx,
                cx,
                y,
                content_w,
                step.subtitle(),
                font::SANS,
                type_size::SM,
                Weight::Regular,
                ctx.theme.text_secondary(),
            );
            y += sh + space::MD;

            y = match step {
                WizardStep::Welcome => steps::render_step_welcome(ctx, &state_for_stage, cx, y, content_w),
                WizardStep::Hardware => steps::render_step_hardware(ctx, &state_for_stage, cx, y, content_w),
                WizardStep::Disks => steps::render_step_disks(ctx, &state_for_stage, cx, y, content_w),
                WizardStep::Account => steps::render_step_account(ctx, &state_for_stage, cx, y, content_w),
                WizardStep::Review => steps::render_step_review(ctx, &state_for_stage, cx, y, content_w),
                WizardStep::Installing => steps::render_step_installing(ctx, &state_for_stage, cx, y, content_w),
                WizardStep::Complete => steps::render_step_complete(ctx, &state_for_stage, cx, y, content_w),
            };

            let total_h = (y + space::MD).max(body_h);
            if let Some(node) = ctx.tree.get_mut(root) {
                node.set_rect(Rect::new(0.0, 0.0, stage_w, total_h));
            }
            ctx.pop();
        });

        ScrollView::new(self.state.content_scroll.clone(), stage_rect, content)
            .backdrop(t.bg_elevated())
            .key(0xA701_0000 + step.index() as u64)
            .render(ctx);

        // 7. Action Footer (`52 px`, Back/Next + <= 1 solid accent_fill CTA).
        self.render_footer(ctx, Rect::new(ix, footer_y, iw, FOOTER_H), step);

        // 8. StatusBar (`28 px`, live Safe Graphics / display / offline / keymap / TPM tier).
        StatusBar::new(Rect::new(ix, status_y, iw, STATUS_BAR_H))
            .status_text(self.state.status_bar_left())
            .right_text(self.state.status_bar_right())
            .render(ctx);
    }
}
