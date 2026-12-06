//! Secure Boot status & typed-confirmation enrolment model and view
//! (`docs/spec/tpm-boot.md` §4.6, §6.2–§6.3).
//!
//! Rendered on Curia's Devices page. Enrolment requires `SetupMode == 1`
//! (when `SetupMode == 0`, the UI explains how to clear the Platform Key in
//! firmware setup) and explicit entry of [`CONFIRM_PHRASE`] before dispatching
//! [`Want::Enroll`].

use pergola::theme::{type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor as ph, TextField};
use pergola::Mutable;

use crate::view::{button, card, em, icon, text, width, CuriaView, Look};

/// Exact confirmation phrase the machine owner must type before Secure Boot
/// key enrolment runs (`tpm-boot.md` §6.3).
pub const CONFIRM_PHRASE: &str = "ENROLL ATRIUM SECURE BOOT";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareMode {
    /// `SetupMode == 1`: Platform Key is cleared; firmware accepts initial PK/KEK/db enrolment.
    SetupMode,
    /// `SetupMode == 0`: User Mode; PK is enrolled and must be cleared in firmware setup first.
    UserMode,
    /// Firmware EFI variables unavailable or unsupported.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecureBootStatus {
    pub tpm_present: bool,
    pub tier: String,
    pub interface: String,
    pub secure_boot_on: Option<bool>,
    pub firmware_mode: FirmwareMode,
    pub atrium_enrolled: bool,
    pub microsoft_cas_preserved: bool,
    pub pk_archived_in_arca: bool,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum EnrolPhase {
    #[default]
    Idle,
    AwaitingTypedConfirmation {
        error: Option<String>,
    },
    Enrolling,
    Done(Result<String, String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Refresh,
    Enroll { confirmation: String },
}

#[derive(Clone, Debug, Default)]
pub struct SecureBootSection {
    pub status: Option<Result<SecureBootStatus, String>>,
    pub phase: EnrolPhase,
    pub wants: Vec<Want>,
}

impl SecureBootSection {
    pub fn new() -> Self {
        Self {
            status: None,
            phase: EnrolPhase::Idle,
            wants: vec![Want::Refresh],
        }
    }

    pub fn refresh(&mut self) {
        self.wants.push(Want::Refresh);
    }

    pub fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    pub fn apply_status(&mut self, res: Result<SecureBootStatus, String>) {
        if let Ok(st) = &res {
            if matches!(self.phase, EnrolPhase::AwaitingTypedConfirmation { .. })
                && (st.firmware_mode != FirmwareMode::SetupMode || st.atrium_enrolled)
            {
                self.phase = EnrolPhase::Idle;
            }
        } else if matches!(self.phase, EnrolPhase::AwaitingTypedConfirmation { .. }) {
            self.phase = EnrolPhase::Idle;
        }
        self.status = Some(res);
    }

    /// Begin the typed-confirmation flow. Never dispatches [`Want::Enroll`] directly.
    pub fn begin_enrol(&mut self) {
        if matches!(self.phase, EnrolPhase::Enrolling) {
            return;
        }
        let Some(Ok(st)) = &self.status else {
            self.phase = EnrolPhase::Done(Err(
                "Secure Boot status is not available yet; cannot start enrolment.".into(),
            ));
            return;
        };
        if st.atrium_enrolled {
            self.phase = EnrolPhase::Done(Ok(
                "Atrium Secure Boot keys are already enrolled.".into(),
            ));
            return;
        }
        match st.firmware_mode {
            FirmwareMode::SetupMode => {
                self.phase = EnrolPhase::AwaitingTypedConfirmation { error: None };
            }
            FirmwareMode::UserMode => {
                self.phase = EnrolPhase::Done(Err(
                    "Firmware is in User Mode (SetupMode == 0). Clear the Platform Key (PK) in your firmware settings to enter Setup Mode first."
                        .into(),
                ));
            }
            FirmwareMode::Unknown => {
                self.phase = EnrolPhase::Done(Err(
                    "UEFI SetupMode variable is unavailable; cannot enroll Secure Boot keys."
                        .into(),
                ));
            }
        }
    }

    pub fn cancel(&mut self) {
        if !matches!(self.phase, EnrolPhase::Enrolling) {
            self.phase = EnrolPhase::Idle;
        }
    }

    /// Validate the owner's typed confirmation phrase. Only emits [`Want::Enroll`]
    /// when `phase` is `AwaitingTypedConfirmation`, firmware is still in
    /// `SetupMode == 1`, and `typed.trim() == CONFIRM_PHRASE`.
    pub fn submit_confirmation(&mut self, typed: &str) -> bool {
        if !matches!(self.phase, EnrolPhase::AwaitingTypedConfirmation { .. }) {
            return false;
        }
        let Some(Ok(st)) = &self.status else {
            self.phase = EnrolPhase::Idle;
            return false;
        };
        if st.firmware_mode != FirmwareMode::SetupMode || st.atrium_enrolled {
            self.phase = EnrolPhase::Done(Err(
                "Firmware is no longer in Setup Mode (SetupMode == 1).".into(),
            ));
            return false;
        }
        if typed.trim() != CONFIRM_PHRASE {
            self.phase = EnrolPhase::AwaitingTypedConfirmation {
                error: Some(format!(
                    "Confirmation phrase did not match. Type \"{CONFIRM_PHRASE}\" exactly."
                )),
            };
            return false;
        }
        self.phase = EnrolPhase::Enrolling;
        self.wants.push(Want::Enroll {
            confirmation: CONFIRM_PHRASE.to_string(),
        });
        true
    }

    pub fn apply_enrol_result(&mut self, res: Result<String, String>) {
        self.phase = EnrolPhase::Done(res);
        self.wants.push(Want::Refresh);
    }

    pub fn summary_lines(&self) -> (String, String, Option<String>) {
        match &self.status {
            None => (
                "Checking Secure Boot and TPM state…".into(),
                "Reading firmware SetupMode and TPM tier".into(),
                None,
            ),
            Some(Err(e)) => (
                "Secure Boot status unavailable".into(),
                e.clone(),
                None,
            ),
            Some(Ok(st)) => {
                let sb_str = match st.secure_boot_on {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "unknown",
                };
                let mode_str = match st.firmware_mode {
                    FirmwareMode::SetupMode => "Setup Mode (SetupMode == 1)",
                    FirmwareMode::UserMode => "User Mode (SetupMode == 0)",
                    FirmwareMode::Unknown => "SetupMode unknown",
                };
                let head = if st.atrium_enrolled && st.secure_boot_on == Some(true) {
                    format!("Secure Boot is active (Tier {})", st.tier)
                } else {
                    format!("Secure Boot is {sb_str} · Tier {} · {mode_str}", st.tier)
                };
                let mut sub = format!("TPM: {} ({})", if st.tpm_present { "present" } else { "absent" }, st.interface);
                if st.atrium_enrolled {
                    sub.push_str(&format!(
                        " · Microsoft UEFI CAs: {} · PK in Arca: {}",
                        if st.microsoft_cas_preserved { "preserved" } else { "missing" },
                        if st.pk_archived_in_arca { "archived" } else { "no" },
                    ));
                }
                let guidance = if st.atrium_enrolled {
                    None
                } else {
                    match st.firmware_mode {
                        FirmwareMode::UserMode => Some(
                            "SetupMode == 0: To enroll Atrium keys, restart into firmware settings and clear the Platform Key (PK) to enter Setup Mode. Microsoft UEFI CAs (2011 & 2023) and Windows CA will stay in db."
                                .to_string(),
                        ),
                        FirmwareMode::SetupMode => Some(
                            "SetupMode == 1: Ready to enroll db (keeping Microsoft UEFI CAs + Atrium boot key), KEK, and a new machine PK stored in Arca."
                                .to_string(),
                        ),
                        FirmwareMode::Unknown => st.detail.clone().or_else(|| {
                            Some("UEFI Secure Boot variables are not exposed by this firmware.".into())
                        }),
                    }
                };
                (head, sub, guidance)
            }
        }
    }
}

/// Parse `atrium-tpm probe` text output into [`SecureBootStatus`].
pub fn parse_atrium_tpm_probe_output(
    text: &str,
    firmware_mode: FirmwareMode,
    atrium_enrolled: bool,
    microsoft_cas_preserved: bool,
    pk_archived_in_arca: bool,
) -> SecureBootStatus {
    let mut present = false;
    let mut interface = String::from("none");
    let mut tier = String::from("N");
    let mut secure_boot_on = None;

    for line in text.lines() {
        if let Some(v) = line.strip_prefix("present: ") {
            present = v.trim() == "true";
        } else if let Some(v) = line.strip_prefix("interface: ") {
            interface = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("tier: ") {
            tier = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("secure_boot: ") {
            secure_boot_on = match v.trim() {
                "on" => Some(true),
                "off" => Some(false),
                _ => None,
            };
        }
    }

    SecureBootStatus {
        tpm_present: present,
        tier,
        interface,
        secure_boot_on,
        firmware_mode,
        atrium_enrolled,
        microsoft_cas_preserved,
        pk_archived_in_arca,
        detail: None,
    }
}

pub fn with_sb(page: &Mutable<SecureBootSection>, f: impl FnOnce(&mut SecureBootSection)) {
    let mut s = page.get_cloned();
    f(&mut s);
    page.set(s);
}

impl CuriaView {
    pub(crate) fn secure_boot_section(&self, ctx: &mut Ctx, x0: f32, pw: f32, y: &mut f32) {
        let sb = self.secure_boot.get_cloned();
        let t = ctx.theme;
        let (head, sub, guidance) = sb.summary_lines();

        let awaiting = matches!(sb.phase, EnrolPhase::AwaitingTypedConfirmation { .. });
        let has_guidance = guidance.is_some();
        let has_done = matches!(sb.phase, EnrolPhase::Done(_));
        let card_h = em(if awaiting {
            196.0
        } else if has_guidance || has_done {
            120.0
        } else {
            84.0
        });

        card(ctx, x0, *y, pw, card_h);
        icon(ctx, x0 + em(16.0), *y + em(14.0), ph::FINGERPRINT, 16.0, t.accent_fg());
        text(ctx, x0 + em(38.0), *y + em(22.0), "Secure Boot", type_size::MD, Weight::Semibold, t.text_primary());
        text(ctx, x0 + em(16.0), *y + em(44.0), &head, type_size::SM, Weight::Medium, t.text_primary());
        text(ctx, x0 + em(16.0), *y + em(64.0), &sub, type_size::XS, Weight::Regular, t.text_secondary());

        let can_begin = matches!(
            &sb.status,
            Some(Ok(st)) if st.firmware_mode == FirmwareMode::SetupMode && !st.atrium_enrolled
        ) && !matches!(sb.phase, EnrolPhase::Enrolling | EnrolPhase::AwaitingTypedConfirmation { .. });

        if can_begin {
            let label = "Enroll Secure Boot keys…";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            let pg = self.secure_boot.clone();
            let field = self.sb_confirm.clone();
            let gpu_pg = self.gpu_trial.clone();
            let sk_pg = self.security_keys.clone();
            let sk_field = self.sk_name.clone();
            button(ctx, x0 + pw - bw - em(16.0), *y + em(16.0), label, Look::Secondary, true, move || {
                crate::gpu_trial::with_gpu(&gpu_pg, crate::gpu_trial::GpuTrialSection::cancel);
                sk_field.set(Default::default());
                crate::security_keys::with_sk(&sk_pg, crate::security_keys::SecurityKeysSection::cancel);
                field.set(Default::default());
                with_sb(&pg, SecureBootSection::begin_enrol);
            });
        } else if matches!(sb.phase, EnrolPhase::Enrolling) {
            let label = "Enrolling…";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            button(ctx, x0 + pw - bw - em(16.0), *y + em(16.0), label, Look::Secondary, false, || {});
        }

        if let Some(g) = guidance {
            text(ctx, x0 + em(16.0), *y + em(88.0), &g, type_size::XS, Weight::Regular, t.text_secondary());
        }

        match &sb.phase {
            EnrolPhase::AwaitingTypedConfirmation { error } => {
                let prompt = format!("Type \"{CONFIRM_PHRASE}\" to confirm");
                text(ctx, x0 + em(16.0), *y + em(114.0), &prompt, type_size::XS, Weight::Medium, t.text_primary());
                let (pg1, f1) = (self.secure_boot.clone(), self.sb_confirm.clone());
                let (pg2, f2) = (self.secure_boot.clone(), self.sb_confirm.clone());
                let (pg3, f3) = (self.secure_boot.clone(), self.sb_confirm.clone());
                TextField::new(self.sb_confirm.clone())
                    .placeholder(CONFIRM_PHRASE)
                    .autofocus(true)
                    .at(x0 + em(16.0), *y + em(130.0))
                    .width((pw - em(260.0)).max(em(220.0)))
                    .on_submit(move |val| {
                        if with_sb_submit(&pg1, val) {
                            f1.set(Default::default());
                        }
                    })
                    .render(ctx);
                let cancel_w = width("Cancel", type_size::SM, Weight::Medium) + em(24.0);
                let confirm_w = width("Confirm enrolment", type_size::SM, Weight::Medium) + em(24.0);
                let cx = x0 + pw - em(16.0) - cancel_w;
                let fx = cx - em(8.0) - confirm_w;
                button(ctx, fx, *y + em(130.0), "Confirm enrolment", Look::Primary, true, move || {
                    let typed = f2.get_cloned().text().to_string();
                    if with_sb_submit(&pg2, &typed) {
                        f2.set(Default::default());
                    }
                });
                button(ctx, cx, *y + em(130.0), "Cancel", Look::Ghost, true, move || {
                    f3.set(Default::default());
                    with_sb(&pg3, SecureBootSection::cancel);
                });
                if let Some(err) = error {
                    text(ctx, x0 + em(16.0), *y + em(174.0), err, type_size::XS, Weight::Regular, t.danger_fg());
                }
            }
            EnrolPhase::Done(Ok(msg)) => {
                text(ctx, x0 + em(16.0), *y + em(104.0), msg, type_size::XS, Weight::Medium, t.accent_fg());
            }
            EnrolPhase::Done(Err(err)) => {
                text(ctx, x0 + em(16.0), *y + em(104.0), err, type_size::XS, Weight::Regular, t.danger_fg());
            }
            EnrolPhase::Idle | EnrolPhase::Enrolling => {}
        }

        *y += card_h + em(12.0);
    }
}

fn with_sb_submit(page: &Mutable<SecureBootSection>, typed: &str) -> bool {
    let mut s = page.get_cloned();
    let ok = s.submit_confirmation(typed);
    page.set(s);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_with(mode: FirmwareMode, sb_on: bool, enrolled: bool) -> SecureBootStatus {
        SecureBootStatus {
            tpm_present: true,
            tier: if enrolled && sb_on { "T".into() } else { "M".into() },
            interface: "crb".into(),
            secure_boot_on: Some(sb_on),
            firmware_mode: mode,
            atrium_enrolled: enrolled,
            microsoft_cas_preserved: enrolled,
            pk_archived_in_arca: enrolled,
            detail: None,
        }
    }

    #[test]
    fn user_mode_setup_mode_0_explains_clearing_pk_and_never_enrolls() {
        let mut s = SecureBootSection::new();
        assert_eq!(s.take_wants(), vec![Want::Refresh]);
        s.apply_status(Ok(status_with(FirmwareMode::UserMode, false, false)));

        let (head, _sub, guidance) = s.summary_lines();
        assert!(head.contains("SetupMode == 0"));
        let g = guidance.expect("guidance for SetupMode == 0");
        assert!(g.contains("clear the Platform Key (PK)"));
        assert!(g.contains("Microsoft UEFI CAs"));

        // Attempting to start or confirm enrolment in SetupMode == 0 MUST refuse.
        s.begin_enrol();
        assert!(matches!(s.phase, EnrolPhase::Done(Err(_))));
        assert!(!s.submit_confirmation(CONFIRM_PHRASE));
        assert!(s.take_wants().is_empty());
    }

    #[test]
    fn setup_mode_1_requires_exact_typed_confirmation_phrase() {
        let mut s = SecureBootSection::new();
        s.take_wants();
        s.apply_status(Ok(status_with(FirmwareMode::SetupMode, false, false)));

        // Direct submit without begin_enrol does nothing.
        assert!(!s.submit_confirmation(CONFIRM_PHRASE));
        assert!(s.take_wants().is_empty());

        // begin_enrol transitions to AwaitingTypedConfirmation without enrolling.
        s.begin_enrol();
        assert!(matches!(s.phase, EnrolPhase::AwaitingTypedConfirmation { error: None }));
        assert!(s.take_wants().is_empty());

        // Empty or wrong phrase fails with error and does NOT emit Want::Enroll.
        assert!(!s.submit_confirmation(""));
        assert!(matches!(s.phase, EnrolPhase::AwaitingTypedConfirmation { error: Some(_) }));
        assert!(!s.submit_confirmation("yes"));
        assert!(!s.submit_confirmation("enroll atrium secure boot"));
        assert!(s.take_wants().is_empty());

        // Exact phrase emits Want::Enroll and enters Enrolling.
        assert!(s.submit_confirmation("  ENROLL ATRIUM SECURE BOOT  "));
        assert_eq!(s.phase, EnrolPhase::Enrolling);
        assert_eq!(
            s.take_wants(),
            vec![Want::Enroll {
                confirmation: CONFIRM_PHRASE.into()
            }]
        );

        // Completion refreshes status.
        s.apply_enrol_result(Ok("Enrolled db, KEK, and PK".into()));
        assert_eq!(s.take_wants(), vec![Want::Refresh]);
    }

    #[test]
    fn leaving_setup_mode_cancels_pending_typed_confirmation() {
        let mut s = SecureBootSection::new();
        s.take_wants();
        s.apply_status(Ok(status_with(FirmwareMode::SetupMode, false, false)));
        s.begin_enrol();
        assert!(matches!(s.phase, EnrolPhase::AwaitingTypedConfirmation { .. }));

        s.apply_status(Ok(status_with(FirmwareMode::UserMode, true, false)));
        assert_eq!(s.phase, EnrolPhase::Idle);
        assert!(!s.submit_confirmation(CONFIRM_PHRASE));
        assert!(s.take_wants().is_empty());
    }

    #[test]
    fn cancel_returns_to_idle_and_parses_probe_output() {
        let mut s = SecureBootSection::new();
        s.take_wants();
        let st = parse_atrium_tpm_probe_output(
            "present: true\ninterface: crb\nsecure_boot: on\ntier: T\n",
            FirmwareMode::UserMode,
            true,
            true,
            true,
        );
        assert_eq!(st.tier, "T");
        assert!(st.tpm_present);
        assert_eq!(st.secure_boot_on, Some(true));
        s.apply_status(Ok(st));
        let (head, sub, guidance) = s.summary_lines();
        assert_eq!(head, "Secure Boot is active (Tier T)");
        assert!(sub.contains("Microsoft UEFI CAs: preserved"));
        assert!(sub.contains("PK in Arca: archived"));
        assert!(guidance.is_none());

        // Verify cancel path.
        let mut s2 = SecureBootSection::new();
        s2.take_wants();
        s2.apply_status(Ok(status_with(FirmwareMode::SetupMode, false, false)));
        s2.begin_enrol();
        s2.cancel();
        assert_eq!(s2.phase, EnrolPhase::Idle);
        assert!(!s2.submit_confirmation(CONFIRM_PHRASE));
    }
}
