//! The 7 Conditor Graphical Installer Wizard Step Views (`docs/spec/conditor.md` §7.3).
//!
//! Strict invariants enforced across every step:
//! - Strictly `pergola::theme::Semantic` tokens (zero `palette::*`, zero hardcoded hex/RGB).
//! - Strictly `<= 7` font atlas pages (`ICONS 14/16/20`, `SANS 11/13/15`, `MONO 13`).
//! - Zero `accent_fill` CTA buttons inside step bodies (the single primary CTA lives in the footer).
//! - Every `Button` with `.icon()` / `.lead()` explicitly pins `.icon_size(14.0)` or `.icon_size(16.0)`.

use atrium_chrome::{
    format_bytes_binary, HardwareCheckRow, HardwareStatus, PartitionBar, PartitionResizeConfig,
    RecoveryConfirmMode, RecoveryKeyCard,
};
use conditor_proto::{
    validate_hostname, validate_persona_name, validate_username, BootFbSource, FdeMode,
    FirmwareKind, HidKind, InstallStage, MatchedGpuDriver, NicKind, TpmTier, MIN_ROOT_BYTES,
};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, Button, Dot, Dropdown, ProgressBar, Segmented, Slider, Stepper, TextField, Toggle,
};
use pergola::Color;

use crate::state::{
    describe_block_reason, persona_swatch_color, StageStatus, WizardState, WizardStep, KEYMAPS,
    LANGUAGES, PERSONA_COLOR_TOKENS, TIMEZONES,
};
use crate::views::{draw_card_frame, draw_icon, draw_status_pill, draw_text, tint_over};

// ────────────────────────────────────────────────────────────────────────────
// Step 1 — Welcome, Language & Input Check
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_welcome(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;

    // Language & Keymap Card
    let card_h = 104.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, card_h),
        t.border_default(),
        t.bg_canvas(),
        radius::MD,
    );

    let pad = space::MD;
    let col_gap = space::MD;
    let col_w = ((w - 2.0 * pad - col_gap) * 0.5).max(140.0);

    draw_icon(ctx, x + pad, y + pad, phosphor::GLOBE, 16.0, t.brand_fg());
    draw_text(
        ctx,
        x + pad + 22.0,
        y + pad,
        col_w - 22.0,
        "Language",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.text_primary(),
    );
    Dropdown::new(
        state.language_idx.clone(),
        state.language_menu.clone(),
        LANGUAGES.iter().copied(),
    )
    .at(x + pad, y + pad + 26.0)
    .width(col_w)
    .render(ctx);

    let rx = x + pad + col_w + col_gap;
    draw_icon(ctx, rx, y + pad, phosphor::KEYBOARD, 16.0, t.brand_fg());
    draw_text(
        ctx,
        rx + 22.0,
        y + pad,
        col_w - 22.0,
        "Keyboard Layout",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.text_primary(),
    );
    let st_km = state.clone();
    Dropdown::new(
        state.keymap_idx.clone(),
        state.keymap_menu.clone(),
        KEYMAPS.iter().map(|(_, label)| *label),
    )
    .at(rx, y + pad + 26.0)
    .width(col_w)
    .on_change(move |_| {
        st_km.revalidate_plan();
    })
    .render(ctx);

    y += card_h + space::MD;

    // Live Keyboard & Pointer Check Card
    let input_h = 178.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, input_h),
        t.border_default(),
        t.bg_canvas(),
        radius::MD,
    );

    let mut iy = y + pad;
    draw_icon(ctx, x + pad, iy, phosphor::KEYBOARD, 16.0, t.accent_fg());
    draw_text(
        ctx,
        x + pad + 22.0,
        iy,
        w - 2.0 * pad - 22.0,
        "Live Keyboard & Pointer Check",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.text_primary(),
    );
    iy += 24.0;

    TextField::new(state.kbd_test_input.clone())
        .placeholder("Type here to test symbols, accents, and modifiers (@#$%-_/)")
        .at(x + pad, iy)
        .width(w - 2.0 * pad)
        .key(0x1001)
        .render(ctx);
    iy += 40.0;

    let last_key = state.last_key_info.get_cloned();
    draw_text(
        ctx,
        x + pad,
        iy,
        w - 2.0 * pad,
        &last_key,
        font::MONO,
        type_size::SM,
        Weight::Regular,
        t.text_secondary(),
    );
    iy += 26.0;

    // Interactive Pointer / Touchpad check tile
    let tile_r = Rect::new(x + pad, iy, w - 2.0 * pad, 56.0);
    let tile_hit = ctx.push(Node::Rect {
        rect: tile_r,
        fill: t.border_default(),
        radius: radius::SM,
    });
    let hov = ctx.is_hovered(tile_hit);
    let prs = ctx.is_pressed(tile_hit);
    let clicks = state.pointer_clicks.get();
    let tile_fill = if prs {
        t.state_pressed().over(t.bg_elevated())
    } else if hov {
        t.state_hover().over(t.bg_elevated())
    } else {
        t.bg_elevated()
    };
    ctx.add(Node::Rect {
        rect: Rect::new(
            tile_r.x() + stroke::DEFAULT,
            tile_r.y() + stroke::DEFAULT,
            (tile_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
            (tile_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
        ),
        fill: tile_fill,
        radius: (radius::SM - stroke::DEFAULT).max(0.0),
    });
    let ic_color = if clicks > 0 {
        t.success_fg()
    } else {
        t.text_secondary()
    };
    draw_icon(
        ctx,
        tile_r.x() + space::SM,
        tile_r.y() + (tile_r.h() - 16.0) * 0.5,
        phosphor::MOUSE_SIMPLE,
        16.0,
        ic_color,
    );
    let ptr_title = if clicks > 0 {
        "Pointer / Touchpad Verified"
    } else {
        "Pointer / Touchpad Check"
    };
    draw_text(
        ctx,
        tile_r.x() + 36.0,
        tile_r.y() + 10.0,
        tile_r.w() - 170.0,
        ptr_title,
        font::SANS,
        type_size::SM,
        Weight::Medium,
        t.text_primary(),
    );
    let ptr_status = state.pointer_status.get_cloned();
    draw_text(
        ctx,
        tile_r.x() + 36.0,
        tile_r.y() + 30.0,
        tile_r.w() - 170.0,
        &ptr_status,
        font::SANS,
        type_size::XS,
        Weight::Regular,
        t.text_secondary(),
    );
    if clicks > 0 {
        draw_status_pill(
            ctx,
            tile_r.x() + tile_r.w() - space::SM,
            tile_r.y() + (tile_r.h() - 22.0) * 0.5,
            phosphor::CHECK_CIRCLE,
            "Verified",
            t.success_fg(),
            tint_over(t.success_fg(), 0.09, t.bg_elevated()),
        );
    } else {
        draw_status_pill(
            ctx,
            tile_r.x() + tile_r.w() - space::SM,
            tile_r.y() + (tile_r.h() - 22.0) * 0.5,
            phosphor::INFO,
            if hov { "Click to test" } else { "Ready" },
            t.info_fg(),
            tint_over(t.info_fg(), 0.09, t.bg_elevated()),
        );
    }
    ctx.pop();
    let st_ptr = state.clone();
    ctx.on_click(tile_hit, move || st_ptr.record_pointer_click());
    ctx.focusable(tile_hit);

    y += input_h + space::MD;

    // Offline & Safe Graphics Guarantee Banner
    let banner_h = 56.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, banner_h),
        t.brand_border(),
        t.brand_bg(),
        radius::SM,
    );
    draw_icon(
        ctx,
        x + space::SM,
        y + (banner_h - 16.0) * 0.5,
        phosphor::SHIELD_CHECK,
        16.0,
        t.brand_fg(),
    );
    draw_text(
        ctx,
        x + 36.0,
        y + 10.0,
        w - 48.0,
        "Offline-first installation with Safe Graphics",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.brand_fg(),
    );
    draw_text(
        ctx,
        x + 36.0,
        y + 30.0,
        w - 48.0,
        "No network required. Native GPU acceleration and TPM/Arca sealing run safely on first boot.",
        font::SANS,
        type_size::XS,
        Weight::Regular,
        t.brand_fg(),
    );

    y + banner_h + space::SM
}

// ────────────────────────────────────────────────────────────────────────────
// Step 2 — Hardware & Display Probe
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_hardware(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;

    // Top summary strip + Refresh button
    let strip_h = 34.0;
    let summary_text = match state.hardware.get_cloned() {
        Some(hw) => format!(
            "{} · {} cores · {} RAM · {}",
            hw.cpu_model,
            hw.cpu_cores,
            format_bytes_binary(hw.ram_bytes),
            hw.arch
        ),
        None => "Waiting for conditord hardware probe…".into(),
    };
    draw_text(
        ctx,
        x,
        y + 8.0,
        (w - 150.0).max(100.0),
        &summary_text,
        font::MONO,
        type_size::SM,
        Weight::Regular,
        t.text_secondary(),
    );
    let st_ref = state.clone();
    Button::secondary("Refresh Probe")
        .lead(phosphor::ARROW_CLOCKWISE)
        .icon_size(14.0)
        .compact()
        .at(x + w - 134.0, y + 4.0)
        .width(134.0)
        .tooltip("Re-probe PCI, HID hotplug, and storage devices")
        .on_click(move || st_ref.refresh_probe())
        .render(ctx);
    y += strip_h + space::XS;

    if let Some(err) = state.probe_error.get_cloned() {
        let eh = 40.0;
        draw_card_frame(
            ctx,
            Rect::new(x, y, w, eh),
            t.danger_fg(),
            tint_over(t.danger_fg(), 0.08, t.bg_elevated()),
            radius::SM,
        );
        draw_icon(ctx, x + space::SM, y + 12.0, phosphor::WARNING_OCTAGON, 16.0, t.danger_fg());
        draw_text(
            ctx,
            x + 34.0,
            y + 12.0,
            w - 46.0,
            &err,
            font::SANS,
            type_size::SM,
            Weight::Medium,
            t.danger_fg(),
        );
        y += eh + space::XS;
    }

    let Some(hw) = state.hardware.get_cloned() else {
        return y + space::MD;
    };
    let disks = state.disks.get_cloned();

    // 1. Firmware (UEFI/BIOS + Secure Boot)
    let fw_mode = match hw.firmware.boot_method {
        FirmwareKind::Uefi => "UEFI",
        FirmwareKind::Bios => "Legacy BIOS",
    };
    let sb_txt = if hw.firmware.secure_boot {
        "Secure Boot ON"
    } else if hw.firmware.setup_mode {
        "SetupMode (enrollable)"
    } else {
        "Secure Boot OFF"
    };
    let fw_row = HardwareCheckRow::new(
        phosphor::CPU,
        "Firmware",
        format!("{fw_mode} · {sb_txt}"),
        if hw.firmware.boot_method == FirmwareKind::Uefi {
            HardwareStatus::Ready
        } else {
            HardwareStatus::SafeMode
        },
    )
    .status_label(fw_mode)
    .expandable(
        state.hw_expanded[0].clone(),
        vec![
            format!("boot_method={fw_mode} arch={}", hw.arch),
            format!(
                "secure_boot={} setup_mode={}",
                hw.firmware.secure_boot, hw.firmware.setup_mode
            ),
        ],
    )
    .at(x, y)
    .width(w);
    let h = fw_row.height_px();
    fw_row.render(ctx);
    y += h + 6.0;

    // 2. Display (UEFI GOP / BIOS VESA + resolution)
    let fb_src = match hw.display.source {
        BootFbSource::EfiFb => "UEFI GOP",
        BootFbSource::VbeFb => "BIOS VESA",
        BootFbSource::SimpleFb => "FDT SimpleFB",
        BootFbSource::Unknown => "BootFb",
    };
    let disp_row = HardwareCheckRow::new(
        phosphor::MONITOR,
        "Display",
        format!(
            "{fb_src} · {}×{} {}bpp ({})",
            hw.display.width, hw.display.height, hw.display.bpp, hw.display.pixel_format
        ),
        if hw.display.bootfb_available {
            HardwareStatus::Ready
        } else {
            HardwareStatus::SafeMode
        },
    )
    .status_label("Safe Graphics")
    .expandable(
        state.hw_expanded[1].clone(),
        vec![
            format!(
                "atrium_bootfb: {fb_src} {}x{} stride={}",
                hw.display.width, hw.display.height, hw.display.stride
            ),
            "frescod scanout: Tier-2 AOT CPU compute (safe live mode)".into(),
        ],
    )
    .at(x, y)
    .width(w);
    let h = disp_row.height_px();
    disp_row.render(ctx);
    y += h + 6.0;

    // 3. GPU (native trial vs Safe Graphics)
    let (gpu_sum, gpu_status, gpu_pill, gpu_details) = if let Some(g) = hw.gpus.first() {
        let st = match g.matched_driver {
            MatchedGpuDriver::AtriumGpuAmd | MatchedGpuDriver::AtriumVirtioGpu
                if g.trial_eligible =>
            {
                HardwareStatus::Ready
            }
            _ => HardwareStatus::SafeMode,
        };
        let pill = match g.matched_driver {
            MatchedGpuDriver::AtriumGpuAmd if g.trial_eligible => "Native Trial",
            MatchedGpuDriver::AtriumVirtioGpu if g.trial_eligible => "VirtIO Trial",
            _ => "Safe Graphics",
        };
        (
            format!("{} [{}]", g.name, g.pci_loc),
            st,
            pill,
            vec![
                format!(
                    "pci={} id={:04x}:{:04x} driver={}",
                    g.pci_loc,
                    g.vendor_id,
                    g.device_id,
                    g.matched_driver.as_hardware_toml_str()
                ),
                g.note.clone(),
            ],
        )
    } else {
        (
            "No discrete PCI GPU matched — Safe Graphics only".into(),
            HardwareStatus::SafeMode,
            "Safe Graphics",
            vec!["Target will boot cleanly via atrium_bootfb + Tier-2 CPU".into()],
        )
    };
    let gpu_row = HardwareCheckRow::new(phosphor::MONITOR, "Graphics (GPU)", gpu_sum, gpu_status)
        .status_label(gpu_pill)
        .expandable(state.hw_expanded[2].clone(), gpu_details)
        .at(x, y)
        .width(w);
    let h = gpu_row.height_px();
    gpu_row.render(ctx);
    y += h + 6.0;

    // 4. Input devices (HID + hotplug)
    let kbd_n = hw
        .hid_devices
        .iter()
        .filter(|d| d.kind == HidKind::Keyboard)
        .count();
    let ptr_n = hw
        .hid_devices
        .iter()
        .filter(|d| matches!(d.kind, HidKind::Mouse | HidKind::Touchpad | HidKind::Touchscreen))
        .count();
    let mut hid_details: Vec<String> = hw
        .hid_devices
        .iter()
        .take(6)
        .map(|d| format!("{} — {} ({:?})", d.dev_node, d.name, d.kind))
        .collect();
    if hid_details.is_empty() {
        hid_details.push("Plug in USB keyboard/mouse and click Refresh Probe".into());
    }
    let hid_row = HardwareCheckRow::new(
        phosphor::KEYBOARD,
        "Input Devices",
        format!("{kbd_n} keyboard · {ptr_n} pointer/touch"),
        if hw.hid_devices.is_empty() {
            HardwareStatus::NotFound
        } else {
            HardwareStatus::Ready
        },
    )
    .status_label(format!("{} HID", hw.hid_devices.len()))
    .expandable(state.hw_expanded[3].clone(), hid_details)
    .at(x, y)
    .width(w);
    let h = hid_row.height_px();
    hid_row.render(ctx);
    y += h + 6.0;

    // 5. Network (Ethernet / Wi-Fi / Offline ready)
    let eth_up = hw
        .nics
        .iter()
        .any(|n| n.kind == NicKind::Ethernet && n.link_up);
    let wifi_up = hw.nics.iter().any(|n| n.kind == NicKind::Wifi && n.link_up);
    let (net_sum, net_st, net_pill): (String, HardwareStatus, &str) = if eth_up {
        ("Ethernet connected · Offline install ready".into(), HardwareStatus::Ready, "Ethernet")
    } else if wifi_up {
        ("Aura Wi-Fi connected · Offline install ready".into(), HardwareStatus::Ready, "Wi-Fi")
    } else {
        (
            "No active link — 100% offline installation supported".into(),
            HardwareStatus::NotFound,
            "Offline OK",
        )
    };
    let mut net_details: Vec<String> = hw
        .nics
        .iter()
        .take(6)
        .map(|n| format!("{} ({:?}, up={}) — {}", n.name, n.kind, n.link_up, n.note))
        .collect();
    if net_details.is_empty() {
        net_details.push("No supported Wi-Fi adapter detected — use Ethernet or continue offline".into());
    }
    let net_row = HardwareCheckRow::new(
        if eth_up {
            phosphor::PLUGS_CONNECTED
        } else {
            phosphor::WIFI_HIGH
        },
        "Network",
        net_sum,
        net_st,
    )
    .status_label(net_pill)
    .expandable(state.hw_expanded[4].clone(), net_details)
    .at(x, y)
    .width(w);
    let h = net_row.height_px();
    net_row.render(ctx);
    y += h + 6.0;

    // 6. Audio
    let audio_sum = if let Some(a) = hw.audio_devices.first() {
        format!("{} ({}) · {} device(s)", a.name, a.driver, hw.audio_devices.len())
    } else {
        "No audio device detected (non-fatal)".into()
    };
    let mut audio_details: Vec<String> = hw
        .audio_devices
        .iter()
        .take(4)
        .map(|a| format!("{} [{}] — {}", a.name, a.driver, a.description))
        .collect();
    if audio_details.is_empty() {
        audio_details.push("Audio is optional during installation".into());
    }
    let audio_row = HardwareCheckRow::new(
        phosphor::SPEAKER_HIGH,
        "Audio",
        audio_sum,
        if hw.audio_devices.is_empty() {
            HardwareStatus::NotFound
        } else {
            HardwareStatus::Ready
        },
    )
    .expandable(state.hw_expanded[5].clone(), audio_details)
    .at(x, y)
    .width(w);
    let h = audio_row.height_px();
    audio_row.render(ctx);
    y += h + 6.0;

    // 7. TPM 2.0 Tier (T / M / N)
    let (tpm_pill, tpm_st, tpm_sum) = match hw.tpm.tier {
        TpmTier::T => (
            "Tier T",
            HardwareStatus::Ready,
            format!("TPM 2.0 ({}) + Atrium Secure Boot", hw.tpm.interface),
        ),
        TpmTier::M => (
            "Tier M",
            HardwareStatus::Ready,
            format!("TPM 2.0 ({}, {}) · Target-PCR sealing on first boot", hw.tpm.interface, hw.tpm.manufacturer),
        ),
        TpmTier::N => (
            "Tier N",
            HardwareStatus::SafeMode,
            "No usable TPM 2.0 — passphrase + RecoveryKeyCard on first boot".into(),
        ),
    };
    let tpm_row = HardwareCheckRow::new(phosphor::SHIELD_CHECK, "TPM 2.0 Security", tpm_sum, tpm_st)
        .status_label(tpm_pill)
        .expandable(
            state.hw_expanded[6].clone(),
            vec![
                format!(
                    "present={} tier={:?} fw={} known_bad={}",
                    hw.tpm.present, hw.tpm.tier, hw.tpm.firmware_version, hw.tpm.known_bad
                ),
                "Sealing machine.tpm & creating 6x5 RecoveryKeyCard happen on first boot (target PCRs).".into(),
            ],
        )
        .at(x, y)
        .width(w);
    let h = tpm_row.height_px();
    tpm_row.render(ctx);
    y += h + 6.0;

    // 8. Storage Disks count
    let (total_d, avail_d, blocked_d) = match &disks {
        Some(list) => {
            let total = list.disks.len();
            let avail = list.disks.iter().filter(|d| d.blocked_reason.is_none()).count();
            (total, avail, total.saturating_sub(avail))
        }
        None => (0, 0, 0),
    };
    let disk_details: Vec<String> = disks
        .as_ref()
        .map(|l| {
            l.disks
                .iter()
                .take(8)
                .map(|d| {
                    let st = match &d.blocked_reason {
                        Some(r) => format!("LOCKED: {}", describe_block_reason(r)),
                        None => "Eligible".into(),
                    };
                    format!(
                        "{} · {} · {} ({})",
                        d.identity.dev_node,
                        d.identity.model,
                        format_bytes_binary(d.identity.size_bytes),
                        st
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let disks_row = HardwareCheckRow::new(
        phosphor::HARD_DRIVE,
        "Storage Disks",
        format!("{avail_d} eligible · {blocked_d} locked ({total_d} total)"),
        if avail_d > 0 {
            HardwareStatus::Ready
        } else {
            HardwareStatus::Error
        },
    )
    .status_label(if avail_d > 0 { "Ready" } else { "No Disk" })
    .expandable(state.hw_expanded[7].clone(), disk_details)
    .at(x, y)
    .width(w);
    let h = disks_row.height_px();
    disks_row.render(ctx);
    y += h + space::SM;

    // GPU trial mode selector (when a trial-eligible GPU was matched)
    if hw.gpus.iter().any(|g| g.trial_eligible) {
        let opt_h = 44.0;
        draw_card_frame(
            ctx,
            Rect::new(x, y, w, opt_h),
            t.border_default(),
            t.bg_canvas(),
            radius::SM,
        );
        draw_text(
            ctx,
            x + space::SM,
            y + 13.0,
            w - 260.0,
            "First-boot GPU mode (15 s rollback-safe confirmation)",
            font::SANS,
            type_size::SM,
            Weight::Medium,
            t.text_primary(),
        );
        let gpu_mode_mut = state
            .enable_gpu_trial
            .sibling(if state.enable_gpu_trial.get() { 0usize } else { 1usize });
        let st_gpu = state.clone();
        Segmented::new(gpu_mode_mut, ["Native Trial", "Safe Graphics"])
            .compact()
            .at(x + w - 232.0, y + 10.0)
            .width(220.0)
            .on_change(move |idx| {
                st_gpu.enable_gpu_trial.set(idx == 0);
                st_gpu.revalidate_plan();
            })
            .render(ctx);
        y += opt_h + space::XS;
    }

    y
}

// ────────────────────────────────────────────────────────────────────────────
// Step 3 — Target Disk & Partitioning
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_disks(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;
    let Some(list) = state.disks.get_cloned() else {
        draw_text(
            ctx,
            x,
            y,
            w,
            "No storage inventory available. Return to Hardware and refresh probe.",
            font::SANS,
            type_size::SM,
            Weight::Regular,
            t.danger_fg(),
        );
        return y + 32.0;
    };

    let selected_idx = state.selected_disk_idx.get();

    // 1. Disk selection cards (hard-blocked disks clearly locked and unselectable!)
    for (idx, disk) in list.disks.iter().enumerate() {
        let is_blocked = disk.blocked_reason.is_some();
        let is_selected = !is_blocked && selected_idx == Some(idx);
        let card_h = 58.0;
        let card_r = Rect::new(x, y, w, card_h);

        let border = if is_selected {
            t.accent_mark()
        } else if is_blocked {
            t.border_default()
        } else {
            t.border_strong()
        };
        let bg = if is_blocked {
            t.bg_surface()
        } else if is_selected {
            tint_over(t.accent_mark(), 0.06, t.bg_elevated())
        } else {
            t.bg_canvas()
        };

        let hit = ctx.push(Node::Rect {
            rect: card_r,
            fill: border,
            radius: radius::SM,
        });
        let hov = !is_blocked && ctx.is_hovered(hit);
        let inner_bg = if hov && !is_selected {
            t.state_hover().over(bg)
        } else {
            bg
        };
        ctx.add(Node::Rect {
            rect: Rect::new(
                card_r.x() + stroke::DEFAULT,
                card_r.y() + stroke::DEFAULT,
                (card_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                (card_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
            ),
            fill: inner_bg,
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });

        let icon = if is_blocked {
            phosphor::LOCK_SIMPLE
        } else {
            phosphor::HARD_DRIVE
        };
        let ic_col = if is_blocked {
            t.danger_fg()
        } else if is_selected {
            t.accent_fg()
        } else {
            t.text_secondary()
        };
        draw_icon(ctx, x + space::SM, y + 12.0, icon, 16.0, ic_col);

        let title_col = if is_blocked {
            t.text_disabled()
        } else {
            t.text_primary()
        };
        let sector_tag = if disk.identity.logical_sector_size == 4096 {
            "4Kn"
        } else {
            "512e"
        };
        let title = format!(
            "{} · {} ({})",
            disk.identity.model,
            format_bytes_binary(disk.identity.size_bytes),
            sector_tag
        );
        draw_text(
            ctx,
            x + 36.0,
            y + 10.0,
            (w - 200.0).max(120.0),
            &title,
            font::SANS,
            type_size::SM,
            Weight::Semibold,
            title_col,
        );

        let sub = format!(
            "/dev/{} · serial {} · {}",
            disk.identity.dev_node, disk.identity.serial, disk.identity.bus_path
        );
        draw_text(
            ctx,
            x + 36.0,
            y + 32.0,
            (w - 200.0).max(120.0),
            &sub,
            font::MONO,
            type_size::SM,
            Weight::Regular,
            if is_blocked {
                t.text_disabled()
            } else {
                t.text_secondary()
            },
        );

        // Right status badge
        if let Some(reason) = &disk.blocked_reason {
            let badge = match reason {
                conditor_proto::BlockReason::LiveMedia => "Live USB Locked",
                conditor_proto::BlockReason::ActiveMount(_) => "Mounted · Locked",
                conditor_proto::BlockReason::ActiveSwap => "Active Swap",
                conditor_proto::BlockReason::ImportedZpool(_) => "Active ZPool",
                conditor_proto::BlockReason::UnsupportedDevice(_) => "Unsupported",
            };
            draw_status_pill(
                ctx,
                x + w - space::SM,
                y + (card_h - 22.0) * 0.5,
                phosphor::LOCK_SIMPLE,
                badge,
                t.danger_fg(),
                tint_over(t.danger_fg(), 0.08, t.bg_surface()),
            );
        } else if is_selected {
            draw_status_pill(
                ctx,
                x + w - space::SM,
                y + (card_h - 22.0) * 0.5,
                phosphor::CHECK_CIRCLE,
                "Selected",
                t.success_fg(),
                tint_over(t.success_fg(), 0.10, t.bg_elevated()),
            );
        } else {
            draw_status_pill(
                ctx,
                x + w - space::SM,
                y + (card_h - 22.0) * 0.5,
                phosphor::HARD_DRIVE,
                "Available",
                t.text_secondary(),
                t.bg_surface(),
            );
        }

        ctx.pop();
        let st_sel = state.clone();
        ctx.on_click(hit, move || {
            let _ = st_sel.select_disk(idx);
        });
        if !is_blocked {
            ctx.focusable(hit);
        }

        y += card_h + space::XS;
    }

    if let Some(notice) = state.disk_notice.get_cloned() {
        draw_text(
            ctx,
            x,
            y,
            w,
            &notice,
            font::SANS,
            type_size::XS,
            Weight::Medium,
            t.warning_fg(),
        );
        y += 20.0;
    }

    // 2. Strategy Segmented control (`Erase Disk` | `Alongside OS` | `Custom`)
    y += space::XXS;
    let st_strat = state.clone();
    Segmented::new(
        state.strategy_idx.clone(),
        ["Erase Disk", "Alongside OS", "Custom"],
    )
    .at(x, y)
    .width(w.min(420.0))
    .on_change(move |idx| st_strat.set_strategy(idx))
    .render(ctx);
    y += 40.0;

    // 3. Before / After Interactive PartitionBar
    let (before_segs, after_segs) = state.partition_preview_segments();
    let mut bar = PartitionBar::before_after(
        Rect::new(x, y, w, 0.0),
        "Before (current disk)",
        before_segs,
        "After (planned Atrium layout)",
        after_segs.clone(),
    )
    .selected(state.selected_segment.clone());

    // Attach drag-resize handle when in Alongside OS mode with a usable free region
    if state.strategy_idx.get() == 1 {
        if let Some(disk) = state.selected_disk() {
            if let Some(region) = state.largest_free_region(&disk) {
                if region.size_bytes >= MIN_ROOT_BYTES && after_segs.len() >= 2 {
                    let split_after = after_segs.len().saturating_sub(2);
                    let st_res = state.clone();
                    bar = bar
                        .resize_handle(PartitionResizeConfig::new(
                            split_after,
                            state.dualboot_size_bytes.clone(),
                            MIN_ROOT_BYTES,
                            region.size_bytes,
                            1024 * 1024 * 1024,
                        ))
                        .on_resize(move |bytes| st_res.set_dualboot_bytes(bytes));
                }
            }
        }
    }
    let bar_h = bar.height_px();
    bar.render(ctx);
    y += bar_h + space::SM;

    // 4. Strategy-specific controls
    let fw_kind = state
        .hardware
        .get_cloned()
        .map(|h| h.firmware.boot_method)
        .unwrap_or(FirmwareKind::Uefi);

    match state.strategy_idx.get() {
        0 => {
            // Erase Disk (+ optional BIOS+GPT/MBR selector when booted in BIOS mode)
            if fw_kind == FirmwareKind::Bios {
                let bh = 86.0;
                draw_card_frame(
                    ctx,
                    Rect::new(x, y, w, bh),
                    t.border_default(),
                    t.bg_canvas(),
                    radius::SM,
                );
                draw_text(
                    ctx,
                    x + space::SM,
                    y + 10.0,
                    w - 24.0,
                    "Legacy BIOS Partition Table (amd64)",
                    font::SANS,
                    type_size::SM,
                    Weight::Semibold,
                    t.text_primary(),
                );
                let st_bl = state.clone();
                Segmented::new(state.bios_layout_idx.clone(), ["BIOS + GPT", "BIOS + MBR"])
                    .compact()
                    .at(x + space::SM, y + 34.0)
                    .width(240.0)
                    .on_change(move |_| st_bl.revalidate_plan())
                    .render(ctx);
                if state.bios_layout_idx.get() == 0 {
                    let st_pmbr = state.clone();
                    Toggle::new(state.bios_active_pmbr.clone(), "Set PMBR active flag")
                        .at(x + 270.0, y + 36.0)
                        .on_change(move |_| st_pmbr.revalidate_plan())
                        .render(ctx);
                }
                y += bh + space::XS;
            }
        }
        1 => {
            // Dual-Boot Alongside OS shrink / allocation controls
            let dh = 104.0;
            draw_card_frame(
                ctx,
                Rect::new(x, y, w, dh),
                t.border_default(),
                t.bg_canvas(),
                radius::SM,
            );
            let max_gib = state
                .selected_disk()
                .and_then(|d| state.largest_free_region(&d))
                .map(|r| (r.size_bytes / (1024 * 1024 * 1024)).max(4))
                .unwrap_or(64) as f64;
            let esp_info = state
                .selected_disk()
                .and_then(|d| state.existing_esp_dev(&d))
                .map(|e| format!("Reusing shared ESP /dev/{e} untouched (Windows Boot Manager preserved)"))
                .unwrap_or_else(|| "No existing EFI System Partition found on selected disk".into());

            draw_text(
                ctx,
                x + space::SM,
                y + 10.0,
                w - 24.0,
                &esp_info,
                font::SANS,
                type_size::SM,
                Weight::Medium,
                t.text_primary(),
            );
            draw_text(
                ctx,
                x + space::SM,
                y + 38.0,
                160.0,
                "Atrium Tessera Size:",
                font::SANS,
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
            let slider_w = (w - 310.0).clamp(120.0, 320.0);
            let st_sl = state.clone();
            Slider::new(state.dualboot_size_gib.clone(), 4.0, max_gib.max(4.0))
                .step(4.0)
                .at(x + 156.0, y + 40.0)
                .width(slider_w)
                .on_change(move |v| st_sl.set_dualboot_gib(v))
                .render(ctx);
            let st_st = state.clone();
            Stepper::new(state.dualboot_size_gib.clone(), 4.0, max_gib.max(4.0), 4.0)
                .suffix("GiB")
                .compact()
                .at(x + 156.0 + slider_w + space::SM, y + 34.0)
                .width(106.0)
                .on_change(move |v| st_st.set_dualboot_gib(v))
                .render(ctx);

            let st_ord = state.clone();
            Toggle::new(state.preserve_boot_order.clone(), "Preserve existing UEFI BootOrder")
                .at(x + space::SM, y + 70.0)
                .on_change(move |_| st_ord.revalidate_plan())
                .render(ctx);
            y += dh + space::XS;
        }
        _ => {
            // Custom Partition Sizing
            let ch = if fw_kind == FirmwareKind::Bios {
                122.0
            } else {
                92.0
            };
            draw_card_frame(
                ctx,
                Rect::new(x, y, w, ch),
                t.border_default(),
                t.bg_canvas(),
                radius::SM,
            );
            draw_text(
                ctx,
                x + space::SM,
                y + 10.0,
                w - 24.0,
                "Custom 1 MiB-Aligned Partition Sizes",
                font::SANS,
                type_size::SM,
                Weight::Semibold,
                t.text_primary(),
            );
            let max_root_gib = state
                .selected_disk()
                .map(|d| (d.identity.size_bytes / (1024 * 1024 * 1024)).saturating_sub(2).max(8))
                .unwrap_or(64) as f64;
            let row_y = y + 36.0;
            draw_text(ctx, x + space::SM, row_y + 4.0, 76.0, "ESP:", font::SANS, type_size::SM, Weight::Regular, t.text_secondary());
            let st_esp = state.clone();
            Stepper::new(state.custom_esp_mib.clone(), 512.0, 2048.0, 128.0)
                .suffix("MiB")
                .compact()
                .at(x + 56.0, row_y)
                .width(108.0)
                .on_change(move |_| st_esp.revalidate_plan())
                .render(ctx);

            draw_text(ctx, x + 182.0, row_y + 4.0, 90.0, "Root:", font::SANS, type_size::SM, Weight::Regular, t.text_secondary());
            let st_root = state.clone();
            Stepper::new(state.custom_root_gib.clone(), 4.0, max_root_gib, 8.0)
                .suffix("GiB")
                .compact()
                .at(x + 226.0, row_y)
                .width(108.0)
                .on_change(move |_| st_root.revalidate_plan())
                .render(ctx);

            draw_text(ctx, x + 350.0, row_y + 4.0, 110.0, "ZRAM GELI:", font::SANS, type_size::SM, Weight::Regular, t.text_secondary());
            let st_z = state.clone();
            Stepper::new(state.custom_zram_gib.clone(), 0.0, 64.0, 4.0)
                .suffix("GiB")
                .compact()
                .at(x + 432.0, row_y)
                .width(102.0)
                .on_change(move |_| st_z.revalidate_plan())
                .render(ctx);

            draw_text(
                ctx,
                x + space::SM,
                row_y + 32.0,
                w - 24.0,
                "Swap uses atrium_zram only; optional cold-page backing uses one-time GELI encryption (dumpdev=NO).",
                font::SANS,
                type_size::XS,
                Weight::Regular,
                t.text_tertiary(),
            );
            if fw_kind == FirmwareKind::Bios {
                let st_bl = state.clone();
                Segmented::new(state.bios_layout_idx.clone(), ["BIOS + GPT", "BIOS + MBR"])
                    .compact()
                    .at(x + space::SM, row_y + 54.0)
                    .width(240.0)
                    .on_change(move |_| st_bl.revalidate_plan())
                    .render(ctx);
            }
            y += ch + space::XS;
        }
    }

    // 4b. Optional Full Disk Encryption (Tessera FDE)
    if state.selected_disk().is_some() {
        let tpm_capable = state.tpm_fde_capable();
        let fde_mode = state.active_fde_mode();
        let needs_secret = matches!(fde_mode, FdeMode::Passphrase | FdeMode::TpmPin);
        let fde_h = if needs_secret { 92.0 } else { 52.0 };
        draw_card_frame(
            ctx,
            Rect::new(x, y, w, fde_h),
            t.border_default(),
            t.bg_canvas(),
            radius::SM,
        );
        draw_text(
            ctx,
            x + space::SM,
            y + 15.0,
            210.0,
            "Full Disk Encryption",
            font::SANS,
            type_size::SM,
            Weight::Semibold,
            t.text_primary(),
        );
        let st_fde = state.clone();
        if tpm_capable {
            Segmented::new(
                state.fde_mode_idx.clone(),
                ["Off", "TPM Auto", "TPM + PIN", "Passphrase"],
            )
            .compact()
            .at(x + 216.0, y + 10.0)
            .width((w - 228.0).max(260.0))
            .on_change(move |_| st_fde.revalidate_plan())
            .render(ctx);
        } else {
            Segmented::new(state.fde_mode_idx.clone(), ["Off", "Passphrase"])
                .compact()
                .at(x + w - 212.0, y + 10.0)
                .width(200.0)
                .on_change(move |_| st_fde.revalidate_plan())
                .render(ctx);
        }
        if needs_secret {
            let st_sec = state.clone();
            let (label, ph, field) = if fde_mode == FdeMode::TpmPin {
                ("TPM Boot PIN (4-64 chars):", "Enter Boot PIN", state.fde_pin.clone())
            } else {
                (
                    "Disk passphrase (8-256 chars):",
                    "Enter disk passphrase",
                    state.fde_passphrase.clone(),
                )
            };
            draw_text(
                ctx,
                x + space::SM,
                y + 52.0,
                210.0,
                label,
                font::SANS,
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            TextField::new(field)
                .placeholder(ph)
                .at(x + 216.0, y + 46.0)
                .width((w - 228.0).clamp(160.0, 320.0))
                .key(0x3101)
                .on_submit(move |_| st_sec.revalidate_plan())
                .render(ctx);
        }
        y += fde_h + space::XS;
    }

    // 5. Validation Warnings (BitLocker, 4Kn, Fast Startup) & Errors
    if let Some(pv) = state.validation.get_cloned() {
        for warn in pv.warnings.iter().take(3) {
            let wh = 34.0;
            draw_card_frame(
                ctx,
                Rect::new(x, y, w, wh),
                t.warning_fg(),
                tint_over(t.warning_fg(), 0.08, t.bg_elevated()),
                radius::XS,
            );
            draw_icon(ctx, x + space::XS, y + 9.0, phosphor::WARNING, 14.0, t.warning_fg());
            draw_text(
                ctx,
                x + 28.0,
                y + 9.0,
                w - 38.0,
                &format!("[{}] {}", warn.code, warn.message),
                font::SANS,
                type_size::XS,
                Weight::Medium,
                t.warning_fg(),
            );
            y += wh + 4.0;
        }
        for err in pv.errors.iter().take(2) {
            let eh = 34.0;
            draw_card_frame(
                ctx,
                Rect::new(x, y, w, eh),
                t.danger_fg(),
                tint_over(t.danger_fg(), 0.08, t.bg_elevated()),
                radius::XS,
            );
            draw_icon(ctx, x + space::XS, y + 9.0, phosphor::WARNING_OCTAGON, 14.0, t.danger_fg());
            draw_text(
                ctx,
                x + 28.0,
                y + 9.0,
                w - 38.0,
                err,
                font::SANS,
                type_size::XS,
                Weight::Medium,
                t.danger_fg(),
            );
            y += eh + 4.0;
        }
    }

    y + space::XS
}

// ────────────────────────────────────────────────────────────────────────────
// Step 4 — Account, Primary Persona & Timezone
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_account(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;
    let pad = space::MD;
    let col_gap = space::MD;
    let col_w = ((w - 2.0 * pad - col_gap) * 0.5).max(160.0);

    // 1. Account & Timezone Card
    let acct_h = 198.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, acct_h),
        t.border_default(),
        t.bg_canvas(),
        radius::MD,
    );

    let mut ay = y + pad;
    // Row 1: Full Name | Username (strictly validated)
    draw_text(ctx, x + pad, ay, col_w, "Full Name", font::SANS, type_size::XS, Weight::Semibold, t.text_secondary());
    draw_text(ctx, x + pad + col_w + col_gap, ay, col_w, "Username (Unix account)", font::SANS, type_size::XS, Weight::Semibold, t.text_secondary());
    ay += 18.0;

    TextField::new(state.full_name.clone())
        .placeholder("Atrium User")
        .at(x + pad, ay)
        .width(col_w)
        .key(0x4001)
        .render(ctx);

    let rx = x + pad + col_w + col_gap;
    TextField::new(state.username.clone())
        .placeholder("atrium")
        .at(rx, ay)
        .width(col_w - 24.0)
        .key(0x4002)
        .render(ctx);

    let u_res = validate_username(state.username.get_cloned().text());
    draw_icon(
        ctx,
        rx + col_w - 18.0,
        ay + 8.0,
        if u_res.is_ok() {
            phosphor::CHECK_CIRCLE
        } else {
            phosphor::WARNING_OCTAGON
        },
        16.0,
        if u_res.is_ok() {
            t.success_fg()
        } else {
            t.danger_fg()
        },
    );
    ay += 36.0;
    if let Err(err) = &u_res {
        draw_text(ctx, rx, ay, col_w, err, font::SANS, type_size::XS, Weight::Medium, t.danger_fg());
    }
    ay += 18.0;

    // Row 2: Hostname (strictly validated) | Timezone
    draw_text(ctx, x + pad, ay, col_w, "Hostname", font::SANS, type_size::XS, Weight::Semibold, t.text_secondary());
    draw_text(ctx, rx, ay, col_w, "Timezone", font::SANS, type_size::XS, Weight::Semibold, t.text_secondary());
    ay += 18.0;

    TextField::new(state.hostname.clone())
        .placeholder("atrium-pc")
        .at(x + pad, ay)
        .width(col_w - 24.0)
        .key(0x4003)
        .render(ctx);
    let h_res = validate_hostname(state.hostname.get_cloned().text());
    draw_icon(
        ctx,
        x + pad + col_w - 18.0,
        ay + 8.0,
        if h_res.is_ok() {
            phosphor::CHECK_CIRCLE
        } else {
            phosphor::WARNING_OCTAGON
        },
        16.0,
        if h_res.is_ok() {
            t.success_fg()
        } else {
            t.danger_fg()
        },
    );

    let st_tz = state.clone();
    Dropdown::new(
        state.timezone_idx.clone(),
        state.timezone_menu.clone(),
        TIMEZONES.iter().copied(),
    )
    .at(rx, ay)
    .width(col_w)
    .on_change(move |_| st_tz.revalidate_plan())
    .render(ctx);
    ay += 38.0;

    if let Err(err) = &h_res {
        draw_text(ctx, x + pad, ay, col_w, err, font::SANS, type_size::XS, Weight::Medium, t.danger_fg());
    } else {
        draw_text(
            ctx,
            x + pad,
            ay + 4.0,
            col_w,
            "Clock format:",
            font::SANS,
            type_size::XS,
            Weight::Medium,
            t.text_secondary(),
        );
    }
    Segmented::new(state.clock_24h_idx.clone(), ["24-hour", "12-hour"])
        .compact()
        .at(rx, ay)
        .width(180.0)
        .render(ctx);

    y += acct_h + space::SM;

    // 2. Primary Personal Persona Summary Card
    let pers_h = 56.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, pers_h),
        t.brand_border(),
        t.brand_bg(),
        radius::SM,
    );
    draw_icon(ctx, x + space::SM, y + 18.0, phosphor::USER_CIRCLE, 20.0, t.brand_fg());
    draw_text(
        ctx,
        x + 42.0,
        y + 10.0,
        w - 54.0,
        "Personal Persona (Always Provisioned)",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.brand_fg(),
    );
    draw_text(
        ctx,
        x + 42.0,
        y + 30.0,
        w - 54.0,
        "Encrypted Tessera key group (XAES-256-GCM). Passcode & 6×5 RecoveryKeyCard enroll on first boot.",
        font::SANS,
        type_size::XS,
        Weight::Regular,
        t.brand_fg(),
    );
    y += pers_h + space::SM;

    // 3. Optional Work Persona Card (crossing OFF by default)
    let work_on = state.enable_work_persona.get();
    let work_h = if work_on { 126.0 } else { 48.0 };
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, work_h),
        t.border_default(),
        t.bg_canvas(),
        radius::SM,
    );
    let st_work = state.clone();
    Toggle::new(
        state.enable_work_persona.clone(),
        "Create a Work persona on first boot",
    )
    .at(x + space::SM, y + 14.0)
    .on_change(move |_| st_work.revalidate_plan())
    .render(ctx);

    if work_on {
        let wy = y + 46.0;
        draw_text(
            ctx,
            x + space::SM,
            wy + 8.0,
            90.0,
            "Name:",
            font::SANS,
            type_size::SM,
            Weight::Medium,
            t.text_secondary(),
        );
        TextField::new(state.work_persona_name.clone())
            .placeholder("work")
            .at(x + 76.0, wy)
            .width(156.0)
            .key(0x4004)
            .render(ctx);

        let wp_res = validate_persona_name(state.work_persona_name.get_cloned().text());
        draw_icon(
            ctx,
            x + 238.0,
            wy + 8.0,
            if wp_res.is_ok() {
                phosphor::CHECK_CIRCLE
            } else {
                phosphor::WARNING_OCTAGON
            },
            16.0,
            if wp_res.is_ok() {
                t.success_fg()
            } else {
                t.danger_fg()
            },
        );

        // 8-colour persona swatch picker (`fresco_protocol::persona`)
        let cur_color_idx = state.work_persona_color_idx.get();
        let mut sx = x + 270.0;
        for (idx, (token, label)) in PERSONA_COLOR_TOKENS.iter().enumerate() {
            let selected = idx == cur_color_idx;
            let ring_r = Rect::new(sx, wy + 4.0, 24.0, 24.0);
            let sw_hit = ctx.add(Node::Rect {
                rect: ring_r,
                fill: if selected {
                    t.accent_mark()
                } else {
                    Color::TRANSPARENT
                },
                radius: radius::PILL,
            });
            ctx.tree.insert(
                Some(sw_hit),
                Node::Rect {
                    rect: Rect::new(sx + 3.0, wy + 7.0, 18.0, 18.0),
                    fill: persona_swatch_color(token, t),
                    radius: radius::PILL,
                },
            );
            ctx.tooltip(sw_hit, *label);
            let st_col = state.clone();
            ctx.on_click(sw_hit, move || {
                st_col.work_persona_color_idx.set(idx);
                st_col.revalidate_plan();
            });
            ctx.focusable(sw_hit);
            sx += 28.0;
        }

        let note = match wp_res {
            Ok(()) => format!(
                "Colour: {} · Cross-persona file/clipboard crossing OFF by default.",
                PERSONA_COLOR_TOKENS[cur_color_idx.min(PERSONA_COLOR_TOKENS.len() - 1)].1
            ),
            Err(err) => err,
        };
        draw_text(
            ctx,
            x + space::SM,
            wy + 44.0,
            w - 24.0,
            &note,
            font::SANS,
            type_size::XS,
            Weight::Regular,
            if state.work_persona_name.get_cloned().text().is_empty()
                || validate_persona_name(state.work_persona_name.get_cloned().text()).is_err()
            {
                t.danger_fg()
            } else {
                t.text_tertiary()
            },
        );
    }
    y += work_h + space::XS;

    // 4. Optional Scratch Developer Workspace Toggle
    let sc_h = 48.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, sc_h),
        t.border_default(),
        t.bg_canvas(),
        radius::SM,
    );
    let st_sc = state.clone();
    Toggle::new(
        state.enable_scratch_workspace.clone(),
        "Enable Scratch developer workspace (/home/<user>/Scratch)",
    )
    .at(x + space::SM, y + 14.0)
    .on_change(move |_| st_sc.revalidate_plan())
    .render(ctx);

    y + sc_h + space::XS
}

// ────────────────────────────────────────────────────────────────────────────
// Step 5 — Review & Destructive Confirm
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_review(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;
    let gap = space::SM;
    let card_w = ((w - gap) * 0.5).max(180.0);
    let card_h = 84.0;

    let hw = state.hardware.get_cloned();
    let disk = state.selected_disk();
    let val = state.validation.get_cloned();

    // 2×2 Summary Cards with quiet "Edit" jump buttons back to steps 2–4
    let fw_str = hw
        .as_ref()
        .map(|h| match h.firmware.boot_method {
            FirmwareKind::Uefi => "UEFI + GPT",
            FirmwareKind::Bios => match state.bios_layout_idx.get() {
                1 => "Legacy BIOS + MBR",
                _ => "Legacy BIOS + GPT",
            },
        })
        .unwrap_or("Unknown");
    let tpm_str = hw
        .as_ref()
        .map(|h| format!("TPM Tier {:?}", h.tpm.tier))
        .unwrap_or_else(|| "TPM Unknown".into());

    render_summary_card(
        ctx,
        Rect::new(x, y, card_w, card_h),
        phosphor::CPU,
        "Hardware & Boot",
        &format!("{fw_str} · {tpm_str}"),
        &state.matched_gpu_summary(),
        WizardStep::Hardware,
        state,
    );

    let strat_name = match state.strategy_idx.get() {
        0 => "Guided Erase Disk",
        1 => "Dual-Boot Alongside OS",
        _ => "Custom Layout",
    };
    let disk_line1 = disk
        .as_ref()
        .map(|d| {
            format!(
                "/dev/{} · {}",
                d.identity.dev_node,
                format_bytes_binary(d.identity.size_bytes)
            )
        })
        .unwrap_or_else(|| "No disk selected".into());
    let disk_line2 = val
        .as_ref()
        .map(|v| format!("{strat_name} · {}", v.root_gpt_label))
        .unwrap_or_else(|| strat_name.into());

    render_summary_card(
        ctx,
        Rect::new(x + card_w + gap, y, card_w, card_h),
        phosphor::HARD_DRIVE,
        "Target Disk & Layout",
        &disk_line1,
        &disk_line2,
        WizardStep::Disks,
        state,
    );
    y += card_h + gap;

    let acct_line1 = format!(
        "{} (@{}) · {}",
        state.username.get_cloned().text(),
        state.hostname.get_cloned().text(),
        state.current_timezone()
    );
    let acct_line2 = format!(
        "{} · Keymap {}",
        state.full_name.get_cloned().text(),
        state.current_keymap_code()
    );
    render_summary_card(
        ctx,
        Rect::new(x, y, card_w, card_h),
        phosphor::USERS,
        "Account & Timezone",
        &acct_line1,
        &acct_line2,
        WizardStep::Account,
        state,
    );

    let pers_line1 = if state.enable_work_persona.get() {
        format!(
            "Personal + Work '{}' ({})",
            state.work_persona_name.get_cloned().text(),
            state.current_work_color_token()
        )
    } else {
        "Personal persona (Work off)".into()
    };
    let pers_line2 = if state.enable_scratch_workspace.get() {
        "Tessera XAES-256-GCM · Scratch ON · OOBE first boot"
    } else {
        "Tessera XAES-256-GCM · zram-only swap · dumpdev=NO"
    };
    render_summary_card(
        ctx,
        Rect::new(x + card_w + gap, y, card_w, card_h),
        phosphor::LOCK_KEY,
        "Personas & Security",
        &pers_line1,
        pers_line2,
        WizardStep::Account,
        state,
    );
    y += card_h + space::SM;

    // Mini PartitionBar preview
    let (_, after_segs) = state.partition_preview_segments();
    let mini_bar = PartitionBar::new(Rect::new(x, y, w, 0.0), after_segs)
        .label("Planned Target Layout")
        .show_legend(true);
    let mb_h = mini_bar.height_px();
    mini_bar.render(ctx);
    y += mb_h + space::SM;

    // Red-bordered Destructive Confirmation Gate Card
    let targets = val
        .as_ref()
        .map(|v| v.destructive_targets.clone())
        .unwrap_or_default();
    let req_phrase = val
        .as_ref()
        .map(|v| v.required_confirmation.clone())
        .unwrap_or_default();
    let model_serial = disk
        .as_ref()
        .map(|d| {
            format!(
                "{} · serial {} (/dev/{})",
                d.identity.model, d.identity.serial, d.identity.dev_node
            )
        })
        .unwrap_or_else(|| "No disk selected".into());
    let target_summary = if targets.is_empty() {
        "No destructive targets reported".into()
    } else {
        format!("Will modify/erase: {}", targets.join(", "))
    };

    let gate_h = 136.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, gate_h),
        t.danger_fg(),
        tint_over(t.danger_fg(), 0.06, t.bg_elevated()),
        radius::MD,
    );
    let pad = space::SM;
    draw_icon(ctx, x + pad, y + pad, phosphor::WARNING_OCTAGON, 16.0, t.danger_fg());
    draw_text(
        ctx,
        x + pad + 22.0,
        y + pad,
        w - 2.0 * pad - 22.0,
        "Destructive Disk Confirmation Required",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.danger_fg(),
    );
    draw_text(
        ctx,
        x + pad,
        y + pad + 22.0,
        w - 2.0 * pad,
        &model_serial,
        font::MONO,
        type_size::SM,
        Weight::Regular,
        t.text_primary(),
    );
    draw_text(
        ctx,
        x + pad,
        y + pad + 42.0,
        w - 2.0 * pad,
        &target_summary,
        font::SANS,
        type_size::XS,
        Weight::Regular,
        t.text_secondary(),
    );

    let prompt = if req_phrase.is_empty() {
        "Plan invalid — fix errors before arming:".into()
    } else {
        format!("Type exact phrase  {req_phrase}  to enable Erase & Install:")
    };
    draw_text(
        ctx,
        x + pad,
        y + pad + 64.0,
        w - 2.0 * pad,
        &prompt,
        font::SANS,
        type_size::SM,
        Weight::Medium,
        t.text_primary(),
    );

    let tf_y = y + pad + 88.0;
    let tf_w = (w - 2.0 * pad - 120.0).clamp(160.0, 280.0);
    let st_sub = state.clone();
    TextField::new(state.confirm_input.clone())
        .placeholder(if req_phrase.is_empty() {
            "ERASE <dev>"
        } else {
            &req_phrase
        })
        .at(x + pad, tf_y)
        .width(tf_w)
        .key(0x5001)
        .on_submit(move |_| {
            let _ = st_sub.arm_and_start_install();
        })
        .render(ctx);

    let matched = state.confirmation_matches();
    draw_status_pill(
        ctx,
        x + pad + tf_w + 114.0,
        tf_y + 5.0,
        if matched {
            phosphor::CHECK_CIRCLE
        } else {
            phosphor::LOCK_SIMPLE
        },
        if matched { "Armed OK" } else { "Locked" },
        if matched {
            t.success_fg()
        } else {
            t.danger_fg()
        },
        tint_over(
            if matched {
                t.success_fg()
            } else {
                t.danger_fg()
            },
            0.10,
            t.bg_elevated(),
        ),
    );

    y += gate_h + space::XS;
    if let Some(err) = state.arm_error.get_cloned() {
        draw_text(
            ctx,
            x,
            y,
            w,
            &err,
            font::SANS,
            type_size::XS,
            Weight::Semibold,
            t.danger_fg(),
        );
        y += 18.0;
    }

    y
}

#[allow(clippy::too_many_arguments)]
fn render_summary_card(
    ctx: &mut Ctx,
    rect: Rect,
    icon: char,
    title: &str,
    line1: &str,
    line2: &str,
    edit_target: WizardStep,
    state: &WizardState,
) {
    let t = ctx.theme;
    draw_card_frame(ctx, rect, t.border_default(), t.bg_canvas(), radius::SM);
    let pad = space::SM;
    draw_icon(ctx, rect.x() + pad, rect.y() + pad, icon, 16.0, t.brand_fg());
    draw_text(
        ctx,
        rect.x() + pad + 22.0,
        rect.y() + pad,
        rect.w() - 96.0,
        title,
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.text_primary(),
    );

    let st_edit = state.clone();
    Button::ghost("Edit")
        .lead(phosphor::PENCIL_SIMPLE)
        .icon_size(14.0)
        .compact()
        .at(rect.x() + rect.w() - 68.0, rect.y() + 6.0)
        .width(60.0)
        .on_click(move || st_edit.go_to_step(edit_target))
        .render(ctx);

    draw_text(
        ctx,
        rect.x() + pad,
        rect.y() + 36.0,
        rect.w() - 2.0 * pad,
        line1,
        font::MONO,
        type_size::SM,
        Weight::Regular,
        t.text_primary(),
    );
    draw_text(
        ctx,
        rect.x() + pad,
        rect.y() + 58.0,
        rect.w() - 2.0 * pad,
        line2,
        font::SANS,
        type_size::XS,
        Weight::Regular,
        t.text_secondary(),
    );
}

// ────────────────────────────────────────────────────────────────────────────
// Step 6 — Installing
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_installing(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;
    let pct = state.install_percent.get();
    let msg = state.install_message.get_cloned();

    // Determinate Progress Card
    let prog_h = 74.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, prog_h),
        t.border_default(),
        t.bg_canvas(),
        radius::MD,
    );
    draw_text(
        ctx,
        x + space::MD,
        y + space::SM,
        w - 92.0,
        &msg,
        font::SANS,
        type_size::SM,
        Weight::Medium,
        t.text_primary(),
    );
    draw_text(
        ctx,
        x + w - 68.0,
        y + space::SM,
        56.0,
        &format!("{pct:>3}%"),
        font::MONO,
        type_size::SM,
        Weight::Semibold,
        t.accent_fg(),
    );
    ProgressBar::new(pct as f32 / 100.0, w - 2.0 * space::MD)
        .at(x + space::MD, y + 46.0)
        .render(ctx);
    y += prog_h + space::SM;

    // Error / Cancel / Diagnostics Banners
    if let Some(err) = state.install_error.get_cloned() {
        let eh = 48.0;
        draw_card_frame(
            ctx,
            Rect::new(x, y, w, eh),
            t.danger_fg(),
            tint_over(t.danger_fg(), 0.08, t.bg_elevated()),
            radius::SM,
        );
        draw_icon(ctx, x + space::SM, y + 16.0, phosphor::WARNING_OCTAGON, 16.0, t.danger_fg());
        draw_text(
            ctx,
            x + 34.0,
            y + 15.0,
            w - 46.0,
            &err,
            font::SANS,
            type_size::SM,
            Weight::Semibold,
            t.danger_fg(),
        );
        y += eh + space::XS;
    }
    if let Some(notice) = state
        .diagnostics_notice
        .get_cloned()
        .or_else(|| state.cancel_notice.get_cloned())
    {
        draw_text(
            ctx,
            x,
            y,
            w,
            &notice,
            font::SANS,
            type_size::XS,
            Weight::Medium,
            t.info_fg(),
        );
        y += 20.0;
    }

    // 6-Stage Crash-Safe Pipeline Checklist
    let stages: [(InstallStage, &str); 6] = [
        (InstallStage::PreflightVerify, "1. Validate target disk identity & mounts"),
        (InstallStage::PartitionAndFormat, "2. Partition & Format (1 MiB aligned + Tessera)"),
        (InstallStage::UnpackAndConfigure, "3. Unpack & Configure base OS + hardware.toml"),
        (InstallStage::SyncAndFsck, "4. Verify Tessera root (offline tessera-fsck)"),
        (InstallStage::StageBootloader, "5. Stage Bootloader (atomic ESP / bootcode)"),
        (InstallStage::RegisterBootEntry, "6. Register Boot Entry (efibootmgr)"),
    ];
    let list_h = stages.len() as f32 * 30.0 + space::SM * 2.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, list_h),
        t.border_default(),
        t.bg_canvas(),
        radius::MD,
    );
    let mut sy = y + space::SM;
    for (stage, label) in stages {
        let st = state.stage_status(stage);
        match st {
            StageStatus::Done => {
                draw_icon(ctx, x + space::MD, sy + 6.0, phosphor::CHECK_CIRCLE, 16.0, t.success_fg());
            }
            StageStatus::Running => {
                draw_icon(ctx, x + space::MD, sy + 6.0, phosphor::ARROW_RIGHT, 16.0, t.accent_fg());
            }
            StageStatus::Failed => {
                draw_icon(ctx, x + space::MD, sy + 6.0, phosphor::WARNING_OCTAGON, 16.0, t.danger_fg());
            }
            StageStatus::Pending => {
                Dot::new(8.0, t.border_strong())
                    .at(x + space::MD + 4.0, sy + 10.0)
                    .render(ctx);
            }
        }
        let col = match st {
            StageStatus::Done => t.text_primary(),
            StageStatus::Running => t.accent_fg(),
            StageStatus::Failed => t.danger_fg(),
            StageStatus::Pending => t.text_tertiary(),
        };
        let weight = if st == StageStatus::Running {
            Weight::Semibold
        } else {
            Weight::Regular
        };
        draw_text(
            ctx,
            x + space::MD + 24.0,
            sy + 6.0,
            w - 130.0,
            label,
            font::SANS,
            type_size::SM,
            weight,
            col,
        );
        let tag = match st {
            StageStatus::Done => "Done",
            StageStatus::Running => "Running",
            StageStatus::Failed => "Failed",
            StageStatus::Pending => "Pending",
        };
        draw_text(
            ctx,
            x + w - 76.0,
            sy + 7.0,
            64.0,
            tag,
            font::SANS,
            type_size::XS,
            Weight::Medium,
            col,
        );
        sy += 30.0;
    }
    y += list_h + space::SM;

    // Expandable Live MONO 13 pt Log Drawer
    let open = state.log_drawer_open.get();
    let logs = state.install_logs.get_cloned();
    let hdr_r = Rect::new(x, y, w, 32.0);
    let hdr_hit = ctx.push(Node::Rect {
        rect: hdr_r,
        fill: t.border_default(),
        radius: radius::SM,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(
            hdr_r.x() + stroke::DEFAULT,
            hdr_r.y() + stroke::DEFAULT,
            (hdr_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
            (hdr_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
        ),
        fill: t.bg_surface(),
        radius: (radius::SM - stroke::DEFAULT).max(0.0),
    });
    draw_icon(
        ctx,
        x + space::XS,
        y + 9.0,
        if open {
            phosphor::CARET_DOWN
        } else {
            phosphor::CARET_RIGHT
        },
        14.0,
        t.text_secondary(),
    );
    draw_icon(ctx, x + 26.0, y + 9.0, phosphor::TERMINAL_WINDOW, 14.0, t.text_secondary());
    draw_text(
        ctx,
        x + 46.0,
        y + 8.0,
        w - 60.0,
        &format!("Installer Log ({} line(s))", logs.len()),
        font::SANS,
        type_size::SM,
        Weight::Medium,
        t.text_primary(),
    );
    ctx.pop();
    let st_log = state.clone();
    ctx.on_click(hdr_hit, move || {
        st_log.log_drawer_open.set(!st_log.log_drawer_open.get());
    });
    ctx.focusable(hdr_hit);
    y += 32.0;

    if open {
        let visible_lines: Vec<String> = logs
            .iter()
            .rev()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let line_h = 18.0;
        let drawer_h = (visible_lines.len().max(1) as f32 * line_h + 16.0).max(56.0);
        ctx.add(Node::Rect {
            rect: Rect::new(x, y + 2.0, w, drawer_h),
            fill: t.terminal_bg(),
            radius: radius::XS,
        });
        let mut ly = y + 10.0;
        if visible_lines.is_empty() {
            draw_text(
                ctx,
                x + space::SM,
                ly,
                w - 2.0 * space::SM,
                "Waiting for conditord log events…",
                font::MONO,
                type_size::SM,
                Weight::Regular,
                t.terminal_text(),
            );
        } else {
            for line in &visible_lines {
                draw_text(
                    ctx,
                    x + space::SM,
                    ly,
                    w - 2.0 * space::SM,
                    line,
                    font::MONO,
                    type_size::SM,
                    Weight::Regular,
                    t.terminal_text(),
                );
                ly += line_h;
            }
        }
        y += drawer_h + space::XS;
    }

    y
}

// ────────────────────────────────────────────────────────────────────────────
// Step 7 — Complete & Reboot
// ────────────────────────────────────────────────────────────────────────────

pub fn render_step_complete(
    ctx: &mut Ctx,
    state: &WizardState,
    x: f32,
    mut y: f32,
    w: f32,
) -> f32 {
    let t = ctx.theme;

    // Hero Completion Card (`SEAL_CHECK` in `success_fg`)
    let hero_h = 168.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, hero_h),
        t.success_fg(),
        t.bg_canvas(),
        radius::MD,
    );
    let badge_sz = 44.0;
    let bx = x + space::LG;
    let by = y + space::MD;
    ctx.add(Node::Rect {
        rect: Rect::new(bx, by, badge_sz, badge_sz),
        fill: tint_over(t.success_fg(), 0.12, t.bg_canvas()),
        radius: radius::PILL,
    });
    draw_icon(
        ctx,
        bx + (badge_sz - 20.0) * 0.5,
        by + (badge_sz - 20.0) * 0.5,
        phosphor::SEAL_CHECK,
        20.0,
        t.success_fg(),
    );

    let tx = bx + badge_sz + space::MD;
    let tw = (w - (tx - x) - space::MD).max(160.0);
    draw_text(
        ctx,
        tx,
        by + 2.0,
        tw,
        "Atrium OS Installation Verified",
        font::SANS,
        type_size::MD,
        Weight::Semibold,
        t.text_primary(),
    );
    let target_desc = state
        .selected_disk()
        .map(|d| format!("Target: /dev/{} ({})", d.identity.dev_node, d.identity.model))
        .unwrap_or_else(|| "Target disk verified".into());
    draw_text(
        ctx,
        tx,
        by + 26.0,
        tw,
        &target_desc,
        font::MONO,
        type_size::SM,
        Weight::Regular,
        t.text_secondary(),
    );

    let root_lbl = state
        .validation
        .get_cloned()
        .map(|v| v.root_gpt_label)
        .unwrap_or_else(|| "atrium-root".into());
    let summary_lines = [
        format!(
            "Account staged: {} ({}) · Root label: {}",
            state.username.get_cloned().text(),
            state.hostname.get_cloned().text(),
            root_lbl
        ),
        "First boot runs atrium-oobe under target PCRs to seal TPM 2.0 and generate your 6×5 RecoveryKeyCard."
            .into(),
        format!("Graphics on first boot: {}", state.matched_gpu_summary()),
    ];
    let mut ly = by + 62.0;
    for line in summary_lines {
        draw_text(
            ctx,
            x + space::LG,
            ly,
            w - 2.0 * space::LG,
            &line,
            font::SANS,
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );
        ly += 24.0;
    }
    y += hero_h + space::MD;

    // Remove Installation Media Notice Card
    let media_h = 64.0;
    draw_card_frame(
        ctx,
        Rect::new(x, y, w, media_h),
        t.warning_fg(),
        tint_over(t.warning_fg(), 0.08, t.bg_elevated()),
        radius::SM,
    );
    draw_icon(
        ctx,
        x + space::MD,
        y + (media_h - 16.0) * 0.5,
        phosphor::EJECT,
        16.0,
        t.warning_fg(),
    );
    draw_text(
        ctx,
        x + space::MD + 26.0,
        y + 12.0,
        w - space::MD * 2.0 - 26.0,
        "Remove installation media before restarting",
        font::SANS,
        type_size::SM,
        Weight::Semibold,
        t.warning_fg(),
    );
    draw_text(
        ctx,
        x + space::MD + 26.0,
        y + 34.0,
        w - space::MD * 2.0 - 26.0,
        "Unplug the live USB drive once the machine restarts so firmware boots your installed Atrium OS.",
        font::SANS,
        type_size::XS,
        Weight::Regular,
        t.text_secondary(),
    );
    y += media_h + space::SM;

    if let Some(code) = state.fde_recovery_key.get_cloned() {
        let mut card = RecoveryKeyCard::new(
            state.fde_recovery_card.clone(),
            Rect::new(x, y, w, 176.0),
            code,
        )
        .title("Tessera Full Disk Encryption Recovery Key")
        .confirm_mode(RecoveryConfirmMode::Checkbox)
        .confirm_label("I have saved this 6×5 recovery key offline");
        let ch = card.height_px();
        card.rect = Rect::new(x, y, w, ch);
        card.render(ctx);
        y += ch + space::SM;
    }

    if let Some(notice) = state.reboot_notice.get_cloned() {
        draw_text(
            ctx,
            x,
            y,
            w,
            &notice,
            font::SANS,
            type_size::SM,
            Weight::Medium,
            t.success_fg(),
        );
        y += 24.0;
    }

    y
}
