//! Reactive wizard state (`Mutable`s wired to a shared `dirty` flag),
//! validation glue, partition preview builders, and install progress polling.

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use atrium_chrome::{
    format_bytes_binary, PartitionKind, PartitionSegment, RecoveryConfirmMode,
    RecoveryKeyCardState, StepItem, StepRailState, StepState,
};
use conditor_proto::{
    default_enable_ab_roots_for_disk, validate_color_token, validate_hostname, validate_keymap,
    validate_persona_name, validate_timezone, validate_username, BlockReason, BootFbSource,
    BootLayout, CancelResult, DetectedOs, DiskInfo, DiskList, FdeMode, FdePlan, FirmwareKind,
    HardwareReport, InstallPlan, InstallProgress, InstallStage, InstallState, MatchedGpuDriver,
    PartitionStrategy, PlanValidation, PlannedPartition, PlannedPartitionRole, TpmTier,
    UserAccountConfig, WorkPersonaConfig, ALIGNMENT_BYTES, BIOS_BOOT_PART_BYTES,
    BIOS_UFS_BOOT_BYTES, GPT_USABLE_OVERHEAD_BYTES, MIN_ESP_NEW_BYTES, MIN_ROOT_BYTES,
};
use pergola::event::{Event, Key, KeyEventKind};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{Mode, Semantic};
use pergola::widgets::{MenuState, ScrollState};
use pergola::Color;

use crate::backend::{InstallStream, InstallerBackend};

pub const STEP_COUNT: usize = 7;
pub const MAX_LOG_RING_LINES: usize = 200;

/// Computes the bounded log-ring length after appending `incoming` lines.
pub fn bounded_log_ring_len(current_len: usize, incoming: usize) -> usize {
    current_len.saturating_add(incoming).min(MAX_LOG_RING_LINES)
}

/// Clamps reported install progress percentage to `0..=100`.
pub fn clamp_install_percent(percent: u8) -> u8 {
    percent.min(100)
}

pub const LANGUAGES: &[&str] = &[
    "English (United States)",
    "English (United Kingdom)",
    "Deutsch (Deutschland)",
    "Français (France)",
    "Español (España)",
    "日本語 (日本)",
];

pub const KEYMAPS: &[(&str, &str)] = &[
    ("us", "US English (QWERTY)"),
    ("us.dvorak", "US Dvorak"),
    ("uk", "UK English"),
    ("de", "German (QWERTZ)"),
    ("fr", "French (AZERTY)"),
    ("jp", "Japanese"),
];

pub const TIMEZONES: &[&str] = &[
    "UTC",
    "America/Los_Angeles",
    "America/New_York",
    "Europe/London",
    "Europe/Berlin",
    "Asia/Kolkata",
    "Asia/Tokyo",
    "Australia/Sydney",
];

/// Canonical 8 persona colour tokens accepted by `conditor_proto::validate_color_token`.
pub const PERSONA_COLOR_TOKENS: &[(&str, &str)] = &[
    ("teal", "Teal"),
    ("blue", "Blue"),
    ("indigo", "Indigo"),
    ("violet", "Violet"),
    ("rose", "Rose"),
    ("amber", "Amber"),
    ("emerald", "Emerald"),
    ("slate", "Slate"),
];

/// Converts an 8-bit sRGB channel to linear `[0.0, 1.0]`.
fn srgb_u8_to_linear(byte: u8) -> f32 {
    let v = byte as f32 / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Resolves one of the 8 Atrium persona colour tokens via `fresco_protocol::persona::rgb`
/// (zero hardcoded hex/RGB literals and zero `palette::*` usage).
pub fn persona_swatch_color(token: &str, theme: Semantic) -> Color {
    let fresco_name = match token {
        "teal" => Some("teal"),
        "blue" => Some("blue"),
        "indigo" => Some("purple"),
        "violet" => Some("pink"),
        "rose" => Some("red"),
        "amber" => Some("orange"),
        "emerald" => Some("green"),
        _ => None,
    };
    match fresco_name.and_then(fresco_protocol::persona::rgb) {
        Some([r, g, b]) => Color::rgba(
            srgb_u8_to_linear(r),
            srgb_u8_to_linear(g),
            srgb_u8_to_linear(b),
            1.0,
        ),
        None => theme.text_secondary(),
    }
}

/// Ordered 7 steps of the Conditor graphical installer wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(usize)]
pub enum WizardStep {
    Welcome = 0,
    Hardware = 1,
    Disks = 2,
    Account = 3,
    Review = 4,
    Installing = 5,
    Complete = 6,
}

impl WizardStep {
    pub const ALL: [WizardStep; STEP_COUNT] = [
        WizardStep::Welcome,
        WizardStep::Hardware,
        WizardStep::Disks,
        WizardStep::Account,
        WizardStep::Review,
        WizardStep::Installing,
        WizardStep::Complete,
    ];

    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Welcome,
            1 => Self::Hardware,
            2 => Self::Disks,
            3 => Self::Account,
            4 => Self::Review,
            5 => Self::Installing,
            _ => Self::Complete,
        }
    }

    pub fn from_one_based(step: usize) -> Option<Self> {
        if (1..=STEP_COUNT).contains(&step) {
            Some(Self::from_index(step - 1))
        } else {
            None
        }
    }

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn rail_label(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Hardware => "Hardware",
            Self::Disks => "Disks",
            Self::Account => "Account",
            Self::Review => "Review",
            Self::Installing => "Installing",
            Self::Complete => "Complete",
        }
    }

    pub const fn page_title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome, Language & Input Check",
            Self::Hardware => "Hardware & Display Probe",
            Self::Disks => "Target Disk & Partitioning",
            Self::Account => "Account, Primary Persona & Timezone",
            Self::Review => "Review & Destructive Confirmation",
            Self::Installing => "Installing Atrium OS",
            Self::Complete => "Installation Complete",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Welcome => "Choose your language and keymap, and test keyboard and pointer input before installing.",
            Self::Hardware => "Verified BSD-native hardware inventory. Live installation runs 100% offline in Safe Graphics.",
            Self::Disks => "Choose an eligible destination disk and partition layout. Live media disks are locked.",
            Self::Account => "Stage your primary account, timezone, and optional Work persona for first-boot setup.",
            Self::Review => "Verify all choices carefully. Typing the exact erase confirmation unlocks installation.",
            Self::Installing => "Writing Atrium OS in 6 crash-safe stages. Do not power off the machine.",
            Self::Complete => "Atrium OS has been installed and verified. Remove installation media before restarting.",
        }
    }
}

/// High-level actions dispatched from UI widgets to the window event loop (`main.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostAction {
    ToggleTheme,
    TryAtriumLive,
    SwitchToTextMode,
    RebootRequested { eject_hint: bool },
    ContinueLiveSession,
    DiagnosticsSaved(String),
}

/// Per-stage checklist status shown on Step 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageStatus {
    Pending,
    Running,
    Done,
    Failed,
}

/// Shared reactive state backing [`crate::views::WizardView`].
#[derive(Clone)]
pub struct WizardState {
    pub backend: Arc<dyn InstallerBackend>,
    pub dirty: Arc<AtomicBool>,

    // Shell & window state
    pub viewport: Mutable<(f32, f32)>,
    pub try_live_mode: Mutable<bool>,
    /// The installer is all there is (its USB stick): no session to go on in.
    pub installer_only: Mutable<bool>,
    pub theme_mode: Mutable<Mode>,
    pub rail_state: StepRailState,
    pub highest_step: Mutable<usize>,
    pub content_scroll: Mutable<ScrollState>,
    pub log_drawer_open: Mutable<bool>,

    // Step 1: Welcome, Language & Input Check
    pub language_idx: Mutable<usize>,
    pub language_menu: Mutable<MenuState>,
    pub keymap_idx: Mutable<usize>,
    pub keymap_menu: Mutable<MenuState>,
    pub kbd_test_input: Mutable<TextEdit>,
    pub last_key_info: Mutable<String>,
    pub pointer_clicks: Mutable<u32>,
    pub pointer_status: Mutable<String>,

    // Step 2: Hardware & Display Probe
    pub hardware: Mutable<Option<HardwareReport>>,
    pub probe_error: Mutable<Option<String>>,
    pub enable_gpu_trial: Mutable<bool>,
    pub hw_expanded: [Mutable<bool>; 8],

    // Step 3: Target Disk & Partitioning
    pub disks: Mutable<Option<DiskList>>,
    pub selected_disk_idx: Mutable<Option<usize>>,
    pub disk_notice: Mutable<Option<String>>,
    pub strategy_idx: Mutable<usize>, // 0 = Erase Disk, 1 = Alongside OS, 2 = Custom
    pub dualboot_size_bytes: Mutable<u64>,
    pub dualboot_size_gib: Mutable<f64>,
    pub preserve_boot_order: Mutable<bool>,
    pub boot_next_once: Mutable<bool>,
    pub bios_layout_idx: Mutable<usize>, // 0 = BIOS+GPT, 1 = BIOS+MBR
    pub bios_active_pmbr: Mutable<bool>,
    pub custom_esp_mib: Mutable<f64>,
    pub custom_root_gib: Mutable<f64>,
    pub custom_zram_gib: Mutable<f64>,
    pub selected_segment: Mutable<Option<usize>>,
    pub fde_mode_idx: Mutable<usize>,
    pub fde_passphrase: Mutable<TextEdit>,
    pub fde_pin: Mutable<TextEdit>,

    // Step 4: Account, Primary Persona & Timezone
    pub full_name: Mutable<TextEdit>,
    pub username: Mutable<TextEdit>,
    pub hostname: Mutable<TextEdit>,
    pub timezone_idx: Mutable<usize>,
    pub timezone_menu: Mutable<MenuState>,
    pub clock_24h_idx: Mutable<usize>, // 0 = 24-hour, 1 = 12-hour (Segmented, 0 accent_fill)
    pub enable_work_persona: Mutable<bool>,
    pub work_persona_name: Mutable<TextEdit>,
    pub work_persona_color_idx: Mutable<usize>,
    pub enable_scratch_workspace: Mutable<bool>,

    // Step 5: Review & Destructive Confirm
    pub validation: Mutable<Option<PlanValidation>>,
    pub confirm_input: Mutable<TextEdit>,
    pub arm_error: Mutable<Option<String>>,

    // Step 6: Installing
    pub install_state: Mutable<InstallState>,
    pub install_stage: Mutable<Option<InstallStage>>,
    pub install_percent: Mutable<u8>,
    pub install_message: Mutable<String>,
    pub install_error: Mutable<Option<String>>,
    pub install_logs: Mutable<VecDeque<String>>,
    pub cancel_notice: Mutable<Option<String>>,
    pub diagnostics_notice: Mutable<Option<String>>,
    pub last_diagnostics_report: Mutable<Option<String>>,
    stream: Arc<Mutex<Option<InstallStream>>>,

    // Step 7: Complete & Reboot
    pub reboot_notice: Mutable<Option<String>>,
    pub fde_recovery_key: Mutable<Option<String>>,
    pub fde_recovery_card: RecoveryKeyCardState,

    // Outgoing actions queue for `main.rs` / tests
    pending_actions: Arc<Mutex<VecDeque<HostAction>>>,
}

impl WizardState {
    pub fn new(
        backend: Arc<dyn InstallerBackend>,
        dirty: Arc<AtomicBool>,
        try_live_mode: bool,
    ) -> Self {
        let mut content_scroll = ScrollState::default();
        content_scroll.fixed_zoom = true;

        let hw_expanded = [
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
            Mutable::with_dirty(false, dirty.clone()),
        ];

        let state = Self {
            backend,
            dirty: dirty.clone(),
            viewport: Mutable::with_dirty((1280.0, 720.0), dirty.clone()),
            try_live_mode: Mutable::with_dirty(try_live_mode, dirty.clone()),
            installer_only: Mutable::with_dirty(false, dirty.clone()),
            theme_mode: Mutable::with_dirty(Mode::Light, dirty.clone()),
            rail_state: StepRailState::with_dirty(0, dirty.clone()),
            highest_step: Mutable::with_dirty(0, dirty.clone()),
            content_scroll: Mutable::with_dirty(content_scroll, dirty.clone()),
            log_drawer_open: Mutable::with_dirty(false, dirty.clone()),

            language_idx: Mutable::with_dirty(0, dirty.clone()),
            language_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            keymap_idx: Mutable::with_dirty(0, dirty.clone()),
            keymap_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            kbd_test_input: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            last_key_info: Mutable::with_dirty("Press keys to test layout & modifiers".into(), dirty.clone()),
            pointer_clicks: Mutable::with_dirty(0, dirty.clone()),
            pointer_status: Mutable::with_dirty("Click or scroll here to verify pointer".into(), dirty.clone()),

            hardware: Mutable::with_dirty(None, dirty.clone()),
            probe_error: Mutable::with_dirty(None, dirty.clone()),
            enable_gpu_trial: Mutable::with_dirty(true, dirty.clone()),
            hw_expanded,

            disks: Mutable::with_dirty(None, dirty.clone()),
            selected_disk_idx: Mutable::with_dirty(None, dirty.clone()),
            disk_notice: Mutable::with_dirty(None, dirty.clone()),
            strategy_idx: Mutable::with_dirty(0, dirty.clone()),
            dualboot_size_bytes: Mutable::with_dirty(64 * 1024 * 1024 * 1024, dirty.clone()),
            dualboot_size_gib: Mutable::with_dirty(64.0, dirty.clone()),
            preserve_boot_order: Mutable::with_dirty(true, dirty.clone()),
            boot_next_once: Mutable::with_dirty(false, dirty.clone()),
            bios_layout_idx: Mutable::with_dirty(0, dirty.clone()),
            bios_active_pmbr: Mutable::with_dirty(false, dirty.clone()),
            custom_esp_mib: Mutable::with_dirty(512.0, dirty.clone()),
            custom_root_gib: Mutable::with_dirty(64.0, dirty.clone()),
            custom_zram_gib: Mutable::with_dirty(0.0, dirty.clone()),
            selected_segment: Mutable::with_dirty(None, dirty.clone()),
            fde_mode_idx: Mutable::with_dirty(0, dirty.clone()),
            fde_passphrase: Mutable::with_dirty(TextEdit::new("").secret(true), dirty.clone()),
            fde_pin: Mutable::with_dirty(TextEdit::new("").secret(true), dirty.clone()),

            full_name: Mutable::with_dirty(TextEdit::new("Atrium User"), dirty.clone()),
            username: Mutable::with_dirty(TextEdit::new("atrium"), dirty.clone()),
            hostname: Mutable::with_dirty(TextEdit::new("atrium-pc"), dirty.clone()),
            timezone_idx: Mutable::with_dirty(0, dirty.clone()),
            timezone_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            clock_24h_idx: Mutable::with_dirty(0, dirty.clone()),
            enable_work_persona: Mutable::with_dirty(false, dirty.clone()),
            work_persona_name: Mutable::with_dirty(TextEdit::new("work"), dirty.clone()),
            work_persona_color_idx: Mutable::with_dirty(1, dirty.clone()), // "blue"
            enable_scratch_workspace: Mutable::with_dirty(false, dirty.clone()),

            validation: Mutable::with_dirty(None, dirty.clone()),
            confirm_input: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            arm_error: Mutable::with_dirty(None, dirty.clone()),

            install_state: Mutable::with_dirty(InstallState::Idle, dirty.clone()),
            install_stage: Mutable::with_dirty(None, dirty.clone()),
            install_percent: Mutable::with_dirty(0, dirty.clone()),
            install_message: Mutable::with_dirty("Preparing installation…".into(), dirty.clone()),
            install_error: Mutable::with_dirty(None, dirty.clone()),
            install_logs: Mutable::with_dirty(VecDeque::new(), dirty.clone()),
            cancel_notice: Mutable::with_dirty(None, dirty.clone()),
            diagnostics_notice: Mutable::with_dirty(None, dirty.clone()),
            last_diagnostics_report: Mutable::with_dirty(None, dirty.clone()),
            stream: Arc::new(Mutex::new(None)),

            reboot_notice: Mutable::with_dirty(None, dirty.clone()),
            fde_recovery_key: Mutable::with_dirty(None, dirty.clone()),
            fde_recovery_card: RecoveryKeyCardState::with_dirty(dirty.clone()),
            pending_actions: Arc::new(Mutex::new(VecDeque::new())),
        };

        state.refresh_probe();
        state
    }

    pub fn push_action(&self, action: HostAction) {
        if let Ok(mut q) = self.pending_actions.lock() {
            q.push_back(action);
        }
    }

    pub fn drain_actions(&self) -> Vec<HostAction> {
        let mut out = Vec::new();
        if let Ok(mut q) = self.pending_actions.lock() {
            while let Some(a) = q.pop_front() {
                out.push(a);
            }
        }
        out
    }

    pub fn current_step(&self) -> WizardStep {
        WizardStep::from_index(self.rail_state.active())
    }

    pub fn set_viewport(&self, w: f32, h: f32) {
        let next = (w.max(320.0), h.max(240.0));
        if self.viewport.get() != next {
            self.viewport.set(next);
        }
    }

    pub fn reset_scroll(&self) {
        let mut st = self.content_scroll.get();
        st.physics.set_position(0.0);
        st.physics_x.set_position(0.0);
        self.content_scroll.set(st);
    }

    /// Queries `ProbeHardware` and `ListDisks` from the active backend, auto-selecting
    /// the first eligible (non-blocked) disk and initializing dual-boot/custom sizes.
    pub fn refresh_probe(&self) {
        let mut err_parts = Vec::new();
        match self.backend.probe_hardware() {
            Ok(hw) => {
                let has_trial = hw.gpus.iter().any(|g| g.trial_eligible);
                self.enable_gpu_trial.set(has_trial);
                self.hardware.set(Some(hw));
            }
            Err(e) => err_parts.push(format!("Hardware probe failed: {e}")),
        }

        match self.backend.list_disks() {
            Ok(list) => {
                let current_dev = self.selected_disk().map(|d| d.identity.dev_node);
                let preserved_idx = current_dev.and_then(|dev| {
                    list.disks
                        .iter()
                        .position(|d| d.identity.dev_node == dev && d.blocked_reason.is_none())
                });
                let chosen = preserved_idx
                    .or_else(|| list.disks.iter().position(|d| d.blocked_reason.is_none()));
                self.disks.set(Some(list));
                self.selected_disk_idx.set(chosen);
                self.sync_disk_defaults();
            }
            Err(e) => err_parts.push(format!("Disk enumeration failed: {e}")),
        }

        if err_parts.is_empty() {
            self.probe_error.set(None);
        } else {
            self.probe_error.set(Some(err_parts.join(" · ")));
        }
        self.revalidate_plan();
    }

    /// Updates dual-boot and custom partition defaults when the selected disk changes.
    fn sync_disk_defaults(&self) {
        let Some(disk) = self.selected_disk() else {
            return;
        };
        let gib = 1024_u64 * 1024 * 1024;
        if let Some(region) = self.largest_free_region(&disk) {
            let max_bytes = region.size_bytes;
            let default_bytes = max_bytes.min(128 * gib).max(MIN_ROOT_BYTES.min(max_bytes));
            let aligned = align_down(default_bytes, ALIGNMENT_BYTES).max(MIN_ROOT_BYTES.min(max_bytes));
            self.dualboot_size_bytes.set(aligned);
            self.dualboot_size_gib.set((aligned as f64 / gib as f64).round().max(4.0));
        } else {
            self.dualboot_size_bytes.set(MIN_ROOT_BYTES);
            self.dualboot_size_gib.set(4.0);
        }

        let usable = disk
            .identity
            .size_bytes
            .saturating_sub(GPT_USABLE_OVERHEAD_BYTES + MIN_ESP_NEW_BYTES);
        let max_gib = (usable / gib).max(4);
        self.custom_root_gib.set(max_gib as f64);
    }

    pub fn selected_disk(&self) -> Option<DiskInfo> {
        let idx = self.selected_disk_idx.get()?;
        let list = self.disks.get_cloned()?;
        list.disks.get(idx).cloned()
    }

    /// Attempts to select disk at `idx`. Hard-refuses any blocked disk (e.g. LiveMedia).
    pub fn select_disk(&self, idx: usize) -> bool {
        let Some(list) = self.disks.get_cloned() else {
            return false;
        };
        let Some(disk) = list.disks.get(idx) else {
            return false;
        };
        if let Some(reason) = &disk.blocked_reason {
            self.disk_notice.set(Some(format!(
                "{} ({}) is locked and cannot be selected: {}",
                disk.identity.dev_node,
                disk.identity.model,
                describe_block_reason(reason)
            )));
            return false;
        }
        self.disk_notice.set(None);
        self.selected_disk_idx.set(Some(idx));
        self.selected_segment.set(None);
        self.sync_disk_defaults();
        self.confirm_input.set(TextEdit::new(""));
        self.arm_error.set(None);
        self.revalidate_plan();
        true
    }

    pub fn set_strategy(&self, idx: usize) {
        let clamped = idx.min(2);
        self.strategy_idx.set(clamped);
        self.confirm_input.set(TextEdit::new(""));
        self.arm_error.set(None);
        self.revalidate_plan();
    }

    pub fn set_dualboot_bytes(&self, bytes: u64) {
        let gib = 1024_u64 * 1024 * 1024;
        let max_b = self
            .selected_disk()
            .and_then(|d| self.largest_free_region(&d))
            .map(|r| r.size_bytes)
            .unwrap_or(MIN_ROOT_BYTES);
        let lo = MIN_ROOT_BYTES.min(max_b);
        let aligned = align_down(bytes.clamp(lo, max_b), ALIGNMENT_BYTES).max(lo);
        self.dualboot_size_bytes.set(aligned);
        let g = (aligned as f64 / gib as f64).round().max(4.0);
        self.dualboot_size_gib.set(g);
        self.revalidate_plan();
    }

    pub fn set_dualboot_gib(&self, gib_val: f64) {
        let gib = 1024_u64 * 1024 * 1024;
        let bytes = (gib_val.max(4.0) * gib as f64).round() as u64;
        self.set_dualboot_bytes(bytes);
    }

    pub fn active_boot_layout(&self) -> BootLayout {
        let fw = self
            .hardware
            .get_cloned()
            .map(|h| h.firmware.boot_method)
            .unwrap_or(FirmwareKind::Uefi);
        match fw {
            FirmwareKind::Uefi => BootLayout::UefiGpt,
            FirmwareKind::Bios => {
                if self.bios_layout_idx.get() == 1 {
                    BootLayout::BiosMbr
                } else {
                    BootLayout::BiosGpt {
                        set_active_pmbr: self.bios_active_pmbr.get(),
                    }
                }
            }
        }
    }

    pub fn largest_free_region(&self, disk: &DiskInfo) -> Option<conditor_proto::FreeRegion> {
        disk.free_regions
            .iter()
            .max_by_key(|r| r.size_bytes)
            .cloned()
    }

    pub fn existing_esp_dev(&self, disk: &DiskInfo) -> Option<String> {
        disk.partitions.iter().find_map(|p| {
            matches!(p.detected_os, DetectedOs::EfiSystemPartition { .. })
                .then(|| p.dev_node.clone())
        })
    }

    pub fn current_keymap_code(&self) -> &'static str {
        let idx = self.keymap_idx.get().min(KEYMAPS.len().saturating_sub(1));
        KEYMAPS[idx].0
    }

    pub fn current_timezone(&self) -> &'static str {
        let idx = self.timezone_idx.get().min(TIMEZONES.len().saturating_sub(1));
        TIMEZONES[idx]
    }

    pub fn current_work_color_token(&self) -> &'static str {
        let idx = self
            .work_persona_color_idx
            .get()
            .min(PERSONA_COLOR_TOKENS.len().saturating_sub(1));
        PERSONA_COLOR_TOKENS[idx].0
    }

    pub fn account_validation_errors(&self) -> Vec<String> {
        let mut errs = Vec::new();
        let u = self.username.get_cloned();
        if let Err(e) = validate_username(u.text()) {
            errs.push(e);
        }
        let h = self.hostname.get_cloned();
        if let Err(e) = validate_hostname(h.text()) {
            errs.push(e);
        }
        if let Err(e) = validate_timezone(self.current_timezone()) {
            errs.push(e);
        }
        if let Err(e) = validate_keymap(self.current_keymap_code()) {
            errs.push(e);
        }
        if self.enable_work_persona.get() {
            let wp = self.work_persona_name.get_cloned();
            if let Err(e) = validate_persona_name(wp.text()) {
                errs.push(e);
            }
            if let Err(e) = validate_color_token(self.current_work_color_token()) {
                errs.push(e);
            }
        }
        errs
    }

    pub fn tpm_fde_capable(&self) -> bool {
        self.hardware
            .get_cloned()
            .is_some_and(|h| matches!(h.tpm.tier, TpmTier::T | TpmTier::M))
    }

    pub fn active_fde_mode(&self) -> FdeMode {
        if self.tpm_fde_capable() {
            match self.fde_mode_idx.get() {
                1 => FdeMode::TpmUnattended,
                2 => FdeMode::TpmPin,
                3 => FdeMode::Passphrase,
                _ => FdeMode::None,
            }
        } else if self.fde_mode_idx.get() == 1 {
            FdeMode::Passphrase
        } else {
            FdeMode::None
        }
    }

    pub fn build_fde_plan(&self) -> Option<FdePlan> {
        let mode = self.active_fde_mode();
        if matches!(mode, FdeMode::None) {
            return None;
        }
        Some(FdePlan {
            mode,
            enc_suite: 1,
            passphrase: (mode == FdeMode::Passphrase)
                .then(|| self.fde_passphrase.get_cloned().text().to_string()),
            pin: (mode == FdeMode::TpmPin)
                .then(|| self.fde_pin.get_cloned().text().to_string()),
            require_root_fde: true,
            enable_data_fde: true,
        })
    }

    pub fn recovery_key_confirmed(&self) -> bool {
        match self.fde_recovery_key.get_cloned() {
            Some(code) => self
                .fde_recovery_card
                .is_confirmed(&code, RecoveryConfirmMode::Checkbox),
            None => true,
        }
    }

    /// Builds the current [`InstallPlan`] from wizard selections.
    pub fn build_install_plan(&self) -> Option<InstallPlan> {
        let disk = self.selected_disk()?;
        let boot_layout = self.active_boot_layout();
        let strategy = match self.strategy_idx.get() {
            0 => PartitionStrategy::GuidedErase { boot_layout },
            1 => {
                let esp = self
                    .existing_esp_dev(&disk)
                    .unwrap_or_else(|| format!("{}p1", disk.identity.dev_node));
                let (off, sz) = match self.largest_free_region(&disk) {
                    Some(r) => {
                        let req = self.dualboot_size_bytes.get().clamp(
                            MIN_ROOT_BYTES.min(r.size_bytes),
                            r.size_bytes,
                        );
                        (
                            align_up(r.offset_bytes.max(ALIGNMENT_BYTES), ALIGNMENT_BYTES),
                            align_down(req, ALIGNMENT_BYTES),
                        )
                    }
                    None => (ALIGNMENT_BYTES, 0),
                };
                PartitionStrategy::DualBootAlongside {
                    existing_esp_dev: esp,
                    offset_bytes: off,
                    size_bytes: sz,
                    preserve_boot_order: self.preserve_boot_order.get(),
                    boot_next_once: self.boot_next_once.get(),
                }
            }
            _ => {
                let partitions = self.build_custom_partitions(&disk, boot_layout);
                PartitionStrategy::Custom {
                    boot_layout,
                    partitions,
                }
            }
        };

        let work_persona = if self.enable_work_persona.get() {
            Some(WorkPersonaConfig {
                name: self.work_persona_name.get_cloned().text().to_string(),
                color_token: self.current_work_color_token().to_string(),
            })
        } else {
            None
        };

        let full_name_edit = self.full_name.get_cloned();
        let username_edit = self.username.get_cloned();
        let hostname_edit = self.hostname.get_cloned();
        let full_name = if full_name_edit.text().trim().is_empty() {
            username_edit.text().to_string()
        } else {
            full_name_edit.text().to_string()
        };

        let zram_geli_backing_bytes = if self.strategy_idx.get() == 2 && self.custom_zram_gib.get() >= 1.0 {
            Some((self.custom_zram_gib.get().round() as u64) * 1024 * 1024 * 1024)
        } else {
            None
        };

        let enable_ab_roots = match &strategy {
            PartitionStrategy::GuidedErase { boot_layout } => default_enable_ab_roots_for_disk(
                *boot_layout,
                disk.identity.size_bytes,
                zram_geli_backing_bytes,
            ),
            _ => false,
        };

        Some(InstallPlan {
            target_disk: disk.identity,
            strategy,
            account: UserAccountConfig {
                username: username_edit.text().to_string(),
                full_name,
                hostname: hostname_edit.text().to_string(),
                timezone: self.current_timezone().to_string(),
                keymap: self.current_keymap_code().to_string(),
                use_24h_clock: self.clock_24h_idx.get() == 0,
                work_persona,
                enable_scratch_workspace: self.enable_scratch_workspace.get(),
            },
            enable_gpu_trial: self.enable_gpu_trial.get(),
            zram_geli_backing_bytes,
            payload_source: None,
            enable_ab_roots,
            fde: self.build_fde_plan(),
        })
    }

    fn build_custom_partitions(
        &self,
        disk: &DiskInfo,
        boot_layout: BootLayout,
    ) -> Vec<PlannedPartition> {
        let mib = 1024_u64 * 1024;
        let gib = 1024_u64 * mib;
        let mut parts = Vec::new();
        let mut cursor = ALIGNMENT_BYTES;
        let end = disk
            .identity
            .size_bytes
            .saturating_sub(ALIGNMENT_BYTES);

        match boot_layout {
            BootLayout::UefiGpt => {
                // Hard safety rule: preserve any existing Windows ESP untouched (`format: false`).
                if let Some(existing_esp) = disk.partitions.iter().find(|p| {
                    matches!(
                        p.detected_os,
                        DetectedOs::EfiSystemPartition {
                            has_microsoft_boot: true,
                            ..
                        }
                    )
                }) {
                    for p in &disk.partitions {
                        let role = if p.dev_node == existing_esp.dev_node {
                            PlannedPartitionRole::EfiSystem { format: false }
                        } else {
                            PlannedPartitionRole::PreserveExisting
                        };
                        parts.push(PlannedPartition {
                            role,
                            label: p.label.clone(),
                            offset_bytes: p.offset_bytes,
                            size_bytes: p.size_bytes,
                            existing_dev: Some(p.dev_node.clone()),
                        });
                        cursor = cursor.max(align_up(
                            p.offset_bytes.saturating_add(p.size_bytes),
                            ALIGNMENT_BYTES,
                        ));
                    }
                    if let Some(free) = self.largest_free_region(disk) {
                        cursor = align_up(free.offset_bytes.max(cursor), ALIGNMENT_BYTES);
                    }
                } else {
                    let esp_bytes =
                        ((self.custom_esp_mib.get().round().max(512.0)) as u64) * mib;
                    parts.push(PlannedPartition {
                        role: PlannedPartitionRole::EfiSystem { format: true },
                        label: Some("atrium-efi".into()),
                        offset_bytes: cursor,
                        size_bytes: esp_bytes,
                        existing_dev: None,
                    });
                    cursor = cursor.saturating_add(esp_bytes);
                }
            }
            BootLayout::BiosGpt { .. } => {
                parts.push(PlannedPartition {
                    role: PlannedPartitionRole::BiosBoot,
                    label: Some("atrium-biosboot".into()),
                    offset_bytes: cursor,
                    size_bytes: BIOS_BOOT_PART_BYTES,
                    existing_dev: None,
                });
                cursor = align_up(cursor.saturating_add(BIOS_BOOT_PART_BYTES), ALIGNMENT_BYTES);
                parts.push(PlannedPartition {
                    role: PlannedPartitionRole::UfsBoot,
                    label: Some("atrium-boot".into()),
                    offset_bytes: cursor,
                    size_bytes: BIOS_UFS_BOOT_BYTES,
                    existing_dev: None,
                });
                cursor = cursor.saturating_add(BIOS_UFS_BOOT_BYTES);
            }
            BootLayout::BiosMbr => {
                parts.push(PlannedPartition {
                    role: PlannedPartitionRole::UfsBoot,
                    label: Some("atrium-boot".into()),
                    offset_bytes: cursor,
                    size_bytes: BIOS_UFS_BOOT_BYTES,
                    existing_dev: None,
                });
                cursor = cursor.saturating_add(BIOS_UFS_BOOT_BYTES);
            }
        }

        let zram_bytes = if self.custom_zram_gib.get() >= 1.0 {
            ((self.custom_zram_gib.get().round()) as u64) * gib
        } else {
            0
        };
        let avail_for_root = end.saturating_sub(cursor).saturating_sub(zram_bytes);
        let req_root = ((self.custom_root_gib.get().round().max(4.0)) as u64) * gib;
        let root_bytes = align_down(req_root.min(avail_for_root), ALIGNMENT_BYTES);

        parts.push(PlannedPartition {
            role: PlannedPartitionRole::TesseraRoot,
            label: Some("atrium-root".into()),
            offset_bytes: cursor,
            size_bytes: root_bytes,
            existing_dev: None,
        });
        cursor = cursor.saturating_add(root_bytes);

        if zram_bytes > 0 && cursor.saturating_add(zram_bytes) <= end {
            parts.push(PlannedPartition {
                role: PlannedPartitionRole::ZramBackingGeli,
                label: Some("atrium-zram".into()),
                offset_bytes: cursor,
                size_bytes: zram_bytes,
                existing_dev: None,
            });
        }
        parts
    }

    /// Calls `ValidatePlan` on the active backend and updates `self.validation`.
    pub fn revalidate_plan(&self) {
        let Some(plan) = self.build_install_plan() else {
            self.validation.set(None);
            return;
        };
        match self.backend.validate_plan(plan) {
            Ok(pv) => {
                self.validation.set(Some(pv));
                self.arm_error.set(None);
            }
            Err(e) => {
                self.validation.set(None);
                self.arm_error.set(Some(e));
            }
        }
    }

    /// Returns whether the user's typed destructive confirmation exactly matches
    /// `validation.required_confirmation` (e.g. `"ERASE nda0"`).
    pub fn confirmation_matches(&self) -> bool {
        let Some(v) = self.validation.get_cloned() else {
            return false;
        };
        if !v.valid || v.required_confirmation.is_empty() {
            return false;
        }
        let typed = self.confirm_input.get_cloned();
        typed.text() == v.required_confirmation
    }

    /// Arms and starts installation via `ArmInstall` + `ExecuteInstall`.
    /// Rejects invalid plans or non-matching confirmation phrases fail-closed.
    pub fn arm_and_start_install(&self) -> Result<(), String> {
        let Some(v) = self.validation.get_cloned() else {
            let msg = "No validated installation plan".to_string();
            self.arm_error.set(Some(msg.clone()));
            return Err(msg);
        };
        if !v.valid {
            let msg = format!("Plan invalid: {}", v.errors.join("; "));
            self.arm_error.set(Some(msg.clone()));
            return Err(msg);
        }
        let typed = self.confirm_input.get_cloned().text().to_string();
        if typed != v.required_confirmation {
            let msg = format!(
                "Type exact confirmation phrase '{}' to unlock installation",
                v.required_confirmation
            );
            self.arm_error.set(Some(msg.clone()));
            return Err(msg);
        }

        let grant = match self.backend.arm_install(v.plan_hash, typed) {
            Ok(g) => g,
            Err(e) => {
                self.arm_error.set(Some(e.clone()));
                return Err(e);
            }
        };

        let stream = match self.backend.start_install(grant.arm_token) {
            Ok(s) => s,
            Err(e) => {
                self.arm_error.set(Some(e.clone()));
                return Err(e);
            }
        };

        if let Ok(mut guard) = self.stream.lock() {
            *guard = Some(stream);
        }

        self.arm_error.set(None);
        self.install_error.set(None);
        self.cancel_notice.set(None);
        self.diagnostics_notice.set(None);
        self.install_state.set(InstallState::Running);
        self.install_stage.set(Some(InstallStage::PreflightVerify));
        self.install_percent.set(0);
        self.install_message
            .set("Starting 6-stage installation pipeline…".into());
        self.install_logs.set(VecDeque::new());

        self.rail_state.set_locked(true);
        self.go_to_step_unchecked(WizardStep::Installing);
        Ok(())
    }

    /// Polls any newly arrived progress frames from the active `InstallStream`.
    /// Returns `true` if any progress event was applied.
    pub fn poll_install_progress(&self) -> bool {
        let updates = {
            let Ok(mut guard) = self.stream.lock() else {
                return false;
            };
            let Some(stream) = guard.as_mut() else {
                return false;
            };
            let items = stream.poll_all();
            if stream.is_closed() {
                *guard = None;
            }
            items
        };

        if updates.is_empty() {
            return false;
        }
        for item in updates {
            self.apply_install_update(item);
        }
        true
    }

    /// Blocks up to `timeout` waiting for the install stream to complete (used by tests).
    pub fn wait_for_install_completion(&self, timeout: Duration) -> InstallState {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            self.poll_install_progress();
            let st = self.install_state.get_cloned();
            if matches!(
                st,
                InstallState::Completed | InstallState::Failed(_) | InstallState::Cancelled
            ) {
                return st;
            }
            if std::time::Instant::now() >= deadline {
                return st;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn apply_install_update(&self, item: Result<InstallProgress, String>) {
        match item {
            Ok(prog) => {
                self.install_stage.set(Some(prog.stage));
                self.install_percent.set(clamp_install_percent(prog.percent));
                self.install_message.set(prog.message.clone());
                if !prog.log_lines.is_empty() {
                    let mut logs = self.install_logs.get_cloned();
                    for line in prog.log_lines {
                        if logs.len() >= MAX_LOG_RING_LINES {
                            logs.pop_front();
                        }
                        logs.push_back(line);
                    }
                    self.install_logs.set(logs);
                }
                match &prog.state {
                    InstallState::Completed => {
                        if let Some(code) = prog.recovery_key {
                            self.fde_recovery_key.set(Some(code));
                        }
                        self.fde_passphrase.set(TextEdit::new("").secret(true));
                        self.fde_pin.set(TextEdit::new("").secret(true));
                        self.install_state.set(InstallState::Completed);
                        self.install_error.set(None);
                        self.rail_state.set_locked(false);
                        self.go_to_step_unchecked(WizardStep::Complete);
                    }
                    InstallState::Failed(msg) => {
                        self.install_state.set(InstallState::Failed(msg.clone()));
                        self.install_error.set(Some(msg.clone()));
                        self.log_drawer_open.set(true);
                        self.rail_state.set_locked(false);
                    }
                    InstallState::Cancelled => {
                        self.install_state.set(InstallState::Cancelled);
                        self.install_error
                            .set(prog.error.or_else(|| Some("Installation cancelled".into())));
                        self.rail_state.set_locked(false);
                    }
                    InstallState::Idle | InstallState::Running => {
                        self.install_state.set(prog.state);
                    }
                }
            }
            Err(err) => {
                self.install_state.set(InstallState::Failed(err.clone()));
                self.install_error.set(Some(err.clone()));
                let mut logs = self.install_logs.get_cloned();
                if logs.len() >= MAX_LOG_RING_LINES {
                    logs.pop_front();
                }
                logs.push_back(format!("[stream error] {err}"));
                self.install_logs.set(logs);
                self.log_drawer_open.set(true);
                self.rail_state.set_locked(false);
            }
        }
    }

    pub fn request_cancel_install(&self) {
        match self.backend.cancel_install() {
            Ok(CancelResult::Cancelled) => {
                self.cancel_notice
                    .set(Some("Install cancelled cleanly before disk writes.".into()));
            }
            Ok(CancelResult::Deferred) => {
                self.cancel_notice
                    .set(Some("Cancellation requested; waiting for safe stage boundary…".into()));
            }
            Ok(CancelResult::CannotCancelInStage) => {
                self.cancel_notice.set(Some(
                    "Cannot interrupt active format/bootloader stage; wait for stage to finish."
                        .into(),
                ));
            }
            Ok(CancelResult::NotRunning) => {
                self.cancel_notice.set(None);
            }
            Err(e) => {
                self.cancel_notice.set(Some(format!("Cancel request failed: {e}")));
            }
        }
    }

    /// Formats a bounded diagnostics report (zero disk writes inside the jailed UI)
    /// and notifies the host loop via [`HostAction::DiagnosticsSaved`].
    pub fn save_diagnostics_log(&self) -> String {
        let mut out = String::new();
        out.push_str("=== Atrium Installer Diagnostics Report ===\n");
        if let Some(hw) = self.hardware.get_cloned() {
            out.push_str(&format!(
                "Arch: {} | Firmware: {:?} (SB={}, Setup={}) | TPM: {:?}\n",
                hw.arch,
                hw.firmware.boot_method,
                hw.firmware.secure_boot,
                hw.firmware.setup_mode,
                hw.tpm.tier
            ));
            out.push_str(&format!(
                "Display: {:?} {}x{} {}bpp\n",
                hw.display.source, hw.display.width, hw.display.height, hw.display.bpp
            ));
        }
        if let Some(disk) = self.selected_disk() {
            out.push_str(&format!(
                "Target Disk: {} ({}, serial={}, {})\n",
                disk.identity.dev_node,
                disk.identity.model,
                disk.identity.serial,
                format_bytes_binary(disk.identity.size_bytes)
            ));
        }
        if let Some(err) = self.install_error.get_cloned() {
            out.push_str(&format!("Error: {err}\n"));
        }
        out.push_str("--- Install Log ---\n");
        for line in self.install_logs.get_cloned() {
            out.push_str(&line);
            out.push('\n');
        }
        self.last_diagnostics_report.set(Some(out.clone()));
        self.diagnostics_notice.set(Some(
            "Diagnostics bundle prepared (ready for export / support).".into(),
        ));
        self.push_action(HostAction::DiagnosticsSaved(out.clone()));
        out
    }

    pub fn request_reboot(&self, eject_hint: bool) {
        match self.backend.reboot(eject_hint) {
            Ok(()) => {
                self.reboot_notice
                    .set(Some("Restart signal sent to conditord. Remove installation media.".into()));
                self.push_action(HostAction::RebootRequested { eject_hint });
            }
            Err(e) => {
                self.reboot_notice.set(Some(format!("Reboot failed: {e}")));
            }
        }
    }

    /// Jumps directly to `step` (used by `--step` demo mode and tests).
    pub fn jump_to_demo_step(&self, step: WizardStep) {
        if step >= WizardStep::Review {
            self.revalidate_plan();
        }
        if step == WizardStep::Installing {
            self.install_state.set(InstallState::Running);
            self.install_stage.set(Some(InstallStage::UnpackAndConfigure));
            self.install_percent.set(58);
            self.install_message
                .set("Unpacking Atrium base system, Laminar kernel, and hardware profile…".into());
            let mut logs = VecDeque::new();
            logs.push_back("[stage 1/6] Verified DiskIdentity & zero active mounts".into());
            logs.push_back("[stage 2/6] Applied 1 MiB-aligned GPT & formatted Tessera root".into());
            logs.push_back("[stage 3/6] Unpacking base userland & kmods (58%)…".into());
            self.install_logs.set(logs);
            self.rail_state.set_locked(true);
        } else if step == WizardStep::Complete {
            self.install_state.set(InstallState::Completed);
            self.install_stage.set(Some(InstallStage::RegisterBootEntry));
            self.install_percent.set(100);
            self.rail_state.set_locked(false);
        } else {
            self.rail_state.set_locked(false);
        }
        let idx = step.index();
        if idx > self.highest_step.get() {
            self.highest_step.set(idx);
        }
        self.rail_state.set_active(idx);
        self.reset_scroll();
    }

    fn go_to_step_unchecked(&self, step: WizardStep) {
        let idx = step.index();
        if idx > self.highest_step.get() {
            self.highest_step.set(idx);
        }
        self.rail_state.set_active(idx);
        self.reset_scroll();
    }

    pub fn go_to_step(&self, step: WizardStep) {
        if self.rail_state.is_locked() {
            return;
        }
        if step == WizardStep::Review {
            self.revalidate_plan();
        }
        self.go_to_step_unchecked(step);
    }

    pub fn can_advance_from(&self, step: WizardStep) -> bool {
        match step {
            WizardStep::Welcome => true,
            WizardStep::Hardware => self.hardware.get_cloned().is_some(),
            WizardStep::Disks => self.validation.get_cloned().is_some_and(|v| {
                if v.valid {
                    return true;
                }
                let secret_now_ready = match self.active_fde_mode() {
                    FdeMode::Passphrase => {
                        (8..=256).contains(&self.fde_passphrase.get_cloned().text().len())
                    }
                    FdeMode::TpmPin => (4..=64).contains(&self.fde_pin.get_cloned().text().len()),
                    _ => false,
                };
                secret_now_ready && !v.errors.is_empty() && v.errors.iter().all(|e| e.starts_with("FDE "))
            }),
            WizardStep::Account => self.account_validation_errors().is_empty(),
            WizardStep::Review => self.confirmation_matches(),
            WizardStep::Installing => false,
            WizardStep::Complete => true,
        }
    }

    pub fn go_back(&self) {
        if self.rail_state.is_locked() {
            return;
        }
        let cur = self.current_step().index();
        if cur > 0 && cur <= WizardStep::Review.index() {
            self.go_to_step(WizardStep::from_index(cur - 1));
        }
    }

    pub fn go_next(&self) {
        let cur = self.current_step();
        match cur {
            WizardStep::Welcome => self.go_to_step(WizardStep::Hardware),
            WizardStep::Hardware => {
                if self.can_advance_from(WizardStep::Hardware) {
                    self.revalidate_plan();
                    self.go_to_step(WizardStep::Disks);
                }
            }
            WizardStep::Disks => {
                self.revalidate_plan();
                if self.can_advance_from(WizardStep::Disks) {
                    self.go_to_step(WizardStep::Account);
                }
            }
            WizardStep::Account => {
                if self.can_advance_from(WizardStep::Account) {
                    self.revalidate_plan();
                    self.go_to_step(WizardStep::Review);
                }
            }
            WizardStep::Review => {
                let _ = self.arm_and_start_install();
            }
            WizardStep::Installing => {}
            WizardStep::Complete => {
                self.request_reboot(true);
            }
        }
    }

    /// Records live keyboard input on Step 1 so the user can verify keymap & modifiers.
    pub fn record_key_event(&self, ev: &Event) {
        if self.current_step() != WizardStep::Welcome {
            return;
        }
        if let Event::Key {
            kind: KeyEventKind::Down,
            key,
            chars,
            modifiers,
        } = ev
        {
            let mut mods = Vec::new();
            if modifiers.shift {
                mods.push("Shift");
            }
            if modifiers.ctrl {
                mods.push("Ctrl");
            }
            if modifiers.alt {
                mods.push("Alt");
            }
            if modifiers.meta {
                mods.push("Super");
            }
            let key_label = if *key == Key::Char && !chars.is_empty() {
                format!("'{chars}'")
            } else {
                format!("{key:?}")
            };
            let summary = if mods.is_empty() {
                format!("Last key: {key_label} ({})", self.current_keymap_code())
            } else {
                format!(
                    "Last key: {} + {key_label} ({})",
                    mods.join("+"),
                    self.current_keymap_code()
                )
            };
            self.last_key_info.set(summary);
        }
    }

    pub fn record_pointer_click(&self) {
        let next = self.pointer_clicks.get().saturating_add(1);
        self.pointer_clicks.set(next);
        self.pointer_status
            .set(format!("Pointer active · {next} click(s) verified"));
    }

    /// Computes [`StepItem`]s for the left `StepRail`.
    pub fn step_items(&self) -> Vec<StepItem> {
        let active = self.current_step();
        let highest = self.highest_step.get();
        let locked = self.rail_state.is_locked();
        let has_disk_warn = self
            .validation
            .get_cloned()
            .is_some_and(|v| !v.warnings.is_empty());
        let has_acct_err = !self.account_validation_errors().is_empty();

        WizardStep::ALL
            .iter()
            .map(|&step| {
                let idx = step.index();
                let st = if step == active {
                    if locked && step != WizardStep::Installing {
                        StepState::Locked
                    } else {
                        StepState::Active
                    }
                } else if locked {
                    StepState::Locked
                } else if active == WizardStep::Complete && idx < WizardStep::Complete.index() {
                    StepState::Completed
                } else if idx < active.index() {
                    if step == WizardStep::Disks && has_disk_warn {
                        StepState::Warning
                    } else if step == WizardStep::Account && has_acct_err {
                        StepState::Warning
                    } else {
                        StepState::Completed
                    }
                } else if idx <= highest && step != WizardStep::Installing && step != WizardStep::Complete {
                    StepState::Completed
                } else if step == WizardStep::Installing || step == WizardStep::Complete {
                    StepState::Locked
                } else {
                    StepState::Pending
                };
                StepItem::new(step.rail_label(), st)
            })
            .collect()
    }

    /// Builds Before & After [`PartitionSegment`]s for the selected disk.
    pub fn partition_preview_segments(&self) -> (Vec<PartitionSegment>, Vec<PartitionSegment>) {
        let Some(disk) = self.selected_disk() else {
            return (Vec::new(), Vec::new());
        };
        let total = disk.identity.size_bytes.max(1);

        // Before segments (sorted by offset, interleaving free gaps).
        let mut before = Vec::new();
        let mut sorted_parts = disk.partitions.clone();
        sorted_parts.sort_by_key(|p| p.offset_bytes);
        let mut cursor = 0_u64;
        for p in &sorted_parts {
            if p.offset_bytes > cursor + ALIGNMENT_BYTES {
                before.push(PartitionSegment::new(
                    "Free Space",
                    p.offset_bytes - cursor,
                    PartitionKind::FreeSpace,
                ));
            }
            let (lbl, kind) = match &p.detected_os {
                DetectedOs::EfiSystemPartition { .. } => ("ESP".to_string(), PartitionKind::EfiSystem),
                DetectedOs::Windows { bitlocker: true, .. } => {
                    ("Windows (BitLocker)".to_string(), PartitionKind::ExistingOs)
                }
                DetectedOs::Windows { .. } => ("Windows".to_string(), PartitionKind::ExistingOs),
                DetectedOs::WindowsMsr => ("MSR".to_string(), PartitionKind::ExistingOs),
                DetectedOs::WindowsRecovery => ("WinRE".to_string(), PartitionKind::ExistingOs),
                DetectedOs::Linux { fs, .. } => (format!("Linux ({fs})"), PartitionKind::ExistingOs),
                DetectedOs::FreeBsd { fs } => (format!("FreeBSD ({fs})"), PartitionKind::ExistingOs),
                DetectedOs::AtriumTessera => ("Atrium".to_string(), PartitionKind::Tessera),
                DetectedOs::Swap => ("Swap".to_string(), PartitionKind::ExistingOs),
                DetectedOs::Unknown => (
                    p.label.clone().unwrap_or_else(|| p.dev_node.clone()),
                    PartitionKind::ExistingOs,
                ),
            };
            before.push(PartitionSegment::new(lbl, p.size_bytes, kind).detail(p.dev_node.clone()));
            cursor = p.offset_bytes.saturating_add(p.size_bytes);
        }
        if total > cursor + ALIGNMENT_BYTES {
            before.push(PartitionSegment::new(
                "Unallocated",
                total - cursor,
                PartitionKind::FreeSpace,
            ));
        }
        if before.is_empty() {
            before.push(PartitionSegment::new(
                "Unallocated",
                total,
                PartitionKind::FreeSpace,
            ));
        }

        // After segments from PlanValidation preview (or fallback preview).
        let mut after = Vec::new();
        if let Some(pv) = self.validation.get_cloned() {
            let mut planned = pv.layout_preview;
            planned.sort_by_key(|p| p.offset_bytes);
            let mut used = 0_u64;
            for p in &planned {
                let (lbl, kind) = match p.role {
                    PlannedPartitionRole::EfiSystem { format: true } => {
                        ("New ESP (FAT32)".into(), PartitionKind::EfiSystem)
                    }
                    PlannedPartitionRole::EfiSystem { format: false } => {
                        ("Shared ESP (kept)".into(), PartitionKind::EfiSystem)
                    }
                    PlannedPartitionRole::BiosBoot => ("BIOS Boot".into(), PartitionKind::BiosBoot),
                    PlannedPartitionRole::UfsBoot => ("UFS /boot".into(), PartitionKind::BiosBoot),
                    PlannedPartitionRole::TesseraRoot => {
                        ("Atrium Tessera".into(), PartitionKind::Tessera)
                    }
                    PlannedPartitionRole::TesseraRootB => {
                        ("Atrium Tessera B".into(), PartitionKind::Tessera)
                    }
                    PlannedPartitionRole::TesseraData => {
                        ("Atrium /var Data".into(), PartitionKind::Tessera)
                    }
                    PlannedPartitionRole::ZramBackingGeli => {
                        ("ZRAM GELI".into(), PartitionKind::BiosBoot)
                    }
                    PlannedPartitionRole::PreserveExisting => (
                        p.label
                            .clone()
                            .or_else(|| p.existing_dev.clone())
                            .unwrap_or_else(|| "Existing OS".into()),
                        PartitionKind::ExistingOs,
                    ),
                };
                after.push(PartitionSegment::new(lbl, p.size_bytes, kind));
                used = used.saturating_add(p.size_bytes);
            }
            if total > used + 64 * ALIGNMENT_BYTES {
                after.push(PartitionSegment::new(
                    "Free",
                    total - used,
                    PartitionKind::FreeSpace,
                ));
            }
        }
        if after.is_empty() {
            if self.strategy_idx.get() == 0 {
                after.push(PartitionSegment::new(
                    "Erase target",
                    total,
                    PartitionKind::WillErase,
                ));
            } else {
                after = before.clone();
            }
        }

        (before, after)
    }

    pub fn stage_status(&self, stage: InstallStage) -> StageStatus {
        let state = self.install_state.get_cloned();
        let current = self.install_stage.get();
        match state {
            InstallState::Completed => StageStatus::Done,
            InstallState::Failed(_) | InstallState::Cancelled => match current {
                Some(cur) if stage.index() < cur.index() => StageStatus::Done,
                Some(cur) if stage.index() == cur.index() => StageStatus::Failed,
                _ => StageStatus::Pending,
            },
            InstallState::Running => match current {
                Some(cur) if stage.index() < cur.index() => StageStatus::Done,
                Some(cur) if stage.index() == cur.index() => StageStatus::Running,
                _ => StageStatus::Pending,
            },
            InstallState::Idle => StageStatus::Pending,
        }
    }

    pub fn status_bar_left(&self) -> String {
        if let Some(hw) = self.hardware.get_cloned() {
            let src = match hw.display.source {
                BootFbSource::EfiFb => "UEFI GOP",
                BootFbSource::VbeFb => "BIOS VESA",
                BootFbSource::SimpleFb => "SimpleFB",
                BootFbSource::Unknown => "BootFb",
            };
            let net = if hw.nics.iter().any(|n| n.link_up) {
                "Ethernet up · Offline ready"
            } else {
                "Offline ready"
            };
            format!(
                "Safe Graphics · {src} {}×{} · {net}",
                hw.display.width, hw.display.height
            )
        } else {
            "Safe Graphics · Offline ready".into()
        }
    }

    pub fn status_bar_right(&self) -> String {
        let km = self.current_keymap_code().to_uppercase();
        let tier = self
            .hardware
            .get_cloned()
            .map(|h| match h.tpm.tier {
                TpmTier::T => "Tier T",
                TpmTier::M => "Tier M",
                TpmTier::N => "Tier N",
            })
            .unwrap_or("Probing…");
        if self.backend.is_demo() {
            format!("DEMO · {km} · {tier}")
        } else {
            format!("{km} · {tier}")
        }
    }

    pub fn matched_gpu_summary(&self) -> String {
        let Some(hw) = self.hardware.get_cloned() else {
            return "Unknown".into();
        };
        if let Some(g) = hw.gpus.first() {
            match g.matched_driver {
                MatchedGpuDriver::AtriumGpuAmd if self.enable_gpu_trial.get() => {
                    format!("{} (native trial armed)", g.name)
                }
                MatchedGpuDriver::AtriumVirtioGpu if self.enable_gpu_trial.get() => {
                    format!("{} (VirtIO GPU trial)", g.name)
                }
                _ => format!("{} (Safe Graphics)", g.name),
            }
        } else {
            "Firmware Safe Graphics (atrium_bootfb)".into()
        }
    }
}

pub fn describe_block_reason(reason: &BlockReason) -> String {
    match reason {
        BlockReason::LiveMedia => "Active live installation media (hard-blocked)".into(),
        BlockReason::ActiveMount(mp) => format!("Has mounted filesystem at {mp}"),
        BlockReason::ActiveSwap => "Contains active swap device".into(),
        BlockReason::ImportedZpool(pool) => format!("Member of imported ZFS pool '{pool}'"),
        BlockReason::UnsupportedDevice(why) => format!("Unsupported device ({why})"),
    }
}

fn align_up(v: u64, align: u64) -> u64 {
    if align == 0 {
        return v;
    }
    let rem = v % align;
    if rem == 0 {
        v
    } else {
        v.saturating_add(align - rem)
    }
}

fn align_down(v: u64, align: u64) -> u64 {
    if align == 0 {
        return v;
    }
    v - (v % align)
}

#[cfg(test)]
mod w20_tests {
    use super::*;

    #[test]
    fn step_and_progress_bounds() {
        for step in 1..=STEP_COUNT {
            let ws = WizardStep::from_one_based(step).unwrap();
            assert_eq!(ws.index(), step - 1);
        }
        assert!(WizardStep::from_one_based(0).is_none());
        assert!(WizardStep::from_one_based(STEP_COUNT + 1).is_none());
        assert_eq!(WizardStep::from_index(99), WizardStep::Complete);
        assert_eq!(clamp_install_percent(250), 100);
        assert_eq!(bounded_log_ring_len(MAX_LOG_RING_LINES, 10), MAX_LOG_RING_LINES);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_wizard_step_one_based_roundtrip() {
        let step: usize = kani::any();
        match WizardStep::from_one_based(step) {
            Some(ws) => {
                assert!(step >= 1 && step <= STEP_COUNT);
                assert!(ws.index() < STEP_COUNT);
                assert_eq!(ws.index() + 1, step);
            }
            None => {
                assert!(step == 0 || step > STEP_COUNT);
            }
        }
        let idx: usize = kani::any();
        assert!(WizardStep::from_index(idx).index() < STEP_COUNT);
    }

    #[kani::proof]
    fn verify_log_ring_len_bounded() {
        let cur: usize = kani::any();
        let inc: usize = kani::any();
        let len = bounded_log_ring_len(cur, inc);
        assert!(len <= MAX_LOG_RING_LINES);
    }

    #[kani::proof]
    fn verify_install_percent_clamped() {
        let pct: u8 = kani::any();
        assert!(clamp_install_percent(pct) <= 100);
    }
}
