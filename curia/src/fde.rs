//! Disk Encryption status & policy management section on Curia's Devices page
//! (`docs/spec/tessera-fde.md`).

use pergola::theme::{type_size, Weight};
use pergola::view::Ctx;
use pergola::widgets::{phosphor as ph, TextField};
use pergola::{Mutable, View};

use crate::gpu_trial::{with_gpu, GpuTrialSection};
use crate::secure_boot::{with_sb, SecureBootSection};
use crate::security_keys::{with_sk, SecurityKeysSection};
use crate::view::{button, card, em, icon, text, width, CuriaView, Look};

/// Snapshot of kernel + Arca Tessera FDE state rendered on the Devices page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdeStatus {
    pub active: bool,
    pub mode: String,
    pub nvols: u8,
    pub exported: bool,
    pub has_stored_mk: bool,
}

impl FdeStatus {
    pub fn is_tpm_mode(&self) -> bool {
        self.mode == "tpm-sealed" || self.mode == "tpm-pin"
    }

    pub fn is_pin_mode(&self) -> bool {
        self.mode == "tpm-pin"
    }
}

/// Interactive panel state for the Disk Encryption card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FdePhase {
    Idle,
    EnteringPin { error: Option<String> },
    Busy(String),
    Done(Result<String, String>),
}

/// Asynchronous requests dispatched from Curia's UI loop to `arcad` / `atrium-fde`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Refresh,
    SetPin { pin: String },
    ClearPin,
    RotateRecovery,
    ResealTpm,
}

#[derive(Clone, Debug)]
pub struct DiskEncryptionSection {
    pub status: Option<Result<FdeStatus, String>>,
    pub phase: FdePhase,
    pub wants: Vec<Want>,
}

impl Default for DiskEncryptionSection {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate a user-supplied TPM Boot PIN (`4..=64` UTF-8 bytes, no control chars).
pub fn validate_boot_pin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 4 || trimmed.len() > 64 {
        return Err("Boot PIN must be 4 to 64 bytes.".into());
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err("Boot PIN cannot contain control characters.".into());
    }
    Ok(trimmed.to_string())
}

impl DiskEncryptionSection {
    pub fn new() -> Self {
        Self {
            status: None,
            phase: FdePhase::Idle,
            wants: vec![Want::Refresh],
        }
    }

    pub fn refresh(&mut self) {
        if !self.wants.iter().any(|w| matches!(w, Want::Refresh)) {
            self.wants.push(Want::Refresh);
        }
    }

    pub fn take_wants(&mut self) -> Vec<Want> {
        std::mem::take(&mut self.wants)
    }

    pub fn apply_status(&mut self, res: Result<FdeStatus, String>) {
        self.status = Some(res);
    }

    pub fn apply_action_result(&mut self, res: Result<String, String>) {
        self.phase = FdePhase::Done(res);
        self.refresh();
    }

    pub fn begin_set_pin(&mut self) {
        if matches!(self.phase, FdePhase::Busy(_)) {
            return;
        }
        if matches!(&self.status, Some(Ok(st)) if st.active && st.is_tpm_mode()) {
            self.phase = FdePhase::EnteringPin { error: None };
        }
    }

    pub fn cancel(&mut self) {
        if !matches!(self.phase, FdePhase::Busy(_)) {
            self.phase = FdePhase::Idle;
        }
    }

    pub fn submit_pin(&mut self, raw: &str) -> bool {
        if !matches!(self.phase, FdePhase::EnteringPin { .. }) {
            return false;
        }
        match validate_boot_pin(raw) {
            Ok(pin) => {
                self.phase = FdePhase::Busy("Setting TPM Boot PIN…".into());
                self.wants.push(Want::SetPin { pin });
                true
            }
            Err(msg) => {
                self.phase = FdePhase::EnteringPin { error: Some(msg) };
                false
            }
        }
    }

    pub fn request_clear_pin(&mut self) {
        if matches!(self.phase, FdePhase::Busy(_)) {
            return;
        }
        self.phase = FdePhase::Busy("Clearing TPM Boot PIN…".into());
        self.wants.push(Want::ClearPin);
    }

    pub fn request_rotate_recovery(&mut self) {
        if matches!(self.phase, FdePhase::Busy(_)) {
            return;
        }
        self.phase = FdePhase::Busy("Rotating recovery key…".into());
        self.wants.push(Want::RotateRecovery);
    }

    pub fn request_reseal_tpm(&mut self) {
        if matches!(self.phase, FdePhase::Busy(_)) {
            return;
        }
        self.phase = FdePhase::Busy("Resealing TPM 2.0 slot…".into());
        self.wants.push(Want::ResealTpm);
    }

    pub fn summary_line(&self) -> (String, bool) {
        match &self.status {
            None => ("Checking disk encryption status…".into(), false),
            Some(Err(e)) => (e.clone(), true),
            Some(Ok(st)) if !st.active => (
                "Unencrypted Tessera root — reinstall with FDE to enable sealed boot".into(),
                false,
            ),
            Some(Ok(st)) => {
                let arca_note = if st.has_stored_mk {
                    "Arca key sealed"
                } else {
                    "Arca import pending"
                };
                (
                    format!(
                        "Active · mode {} · {} volume(s) · {arca_note}",
                        st.mode, st.nvols
                    ),
                    false,
                )
            }
        }
    }
}

pub(crate) fn with_fde<R>(
    page: &Mutable<DiskEncryptionSection>,
    f: impl FnOnce(&mut DiskEncryptionSection) -> R,
) -> R {
    let mut s = page.get_cloned();
    let out = f(&mut s);
    page.set(s);
    out
}

fn with_fde_submit(page: &Mutable<DiskEncryptionSection>, typed: &str) -> bool {
    with_fde(page, |s| s.submit_pin(typed))
}

impl CuriaView {
    pub(crate) fn fde_section(&self, ctx: &mut Ctx, x0: f32, pw: f32, y: &mut f32) {
        let fde = self.fde.get_cloned();
        let t = ctx.theme;
        let (summary, summary_is_err) = fde.summary_line();
        let st_opt = match &fde.status {
            Some(Ok(st)) => Some(st.clone()),
            _ => None,
        };

        let entering = matches!(fde.phase, FdePhase::EnteringPin { .. });
        let busy = matches!(fde.phase, FdePhase::Busy(_));
        let has_notice = matches!(fde.phase, FdePhase::Busy(_) | FdePhase::Done(_));
        let entering_err = matches!(fde.phase, FdePhase::EnteringPin { error: Some(_) });

        let mut extra_h = 0.0;
        if entering {
            extra_h += if entering_err { 84.0 } else { 62.0 };
        } else if has_notice {
            extra_h += 24.0;
        }
        let card_h = em(78.0 + extra_h);

        card(ctx, x0, *y, pw, card_h);
        icon(ctx, x0 + em(16.0), *y + em(14.0), ph::LOCK, 16.0, t.accent_fg());
        text(
            ctx,
            x0 + em(38.0),
            *y + em(22.0),
            "Disk Encryption",
            type_size::MD,
            Weight::Semibold,
            t.text_primary(),
        );
        text(
            ctx,
            x0 + em(16.0),
            *y + em(46.0),
            &summary,
            type_size::XS,
            Weight::Regular,
            if summary_is_err {
                t.danger_fg()
            } else {
                t.text_secondary()
            },
        );

        if let Some(st) = st_opt.filter(|s| s.active) {
            let mut bx = x0 + pw - em(16.0);
            if st.is_tpm_mode() && !entering && !busy {
                let pin_label = if st.is_pin_mode() { "Change PIN…" } else { "Set PIN…" };
                let pw_btn = width(pin_label, type_size::SM, Weight::Medium) + em(20.0);
                bx -= pw_btn;
                let (fde_pg, fde_field) = (self.fde.clone(), self.fde_pin.clone());
                let (sb_pg, sb_field) = (self.secure_boot.clone(), self.sb_confirm.clone());
                let gpu_pg = self.gpu_trial.clone();
                let (sk_pg, sk_field) = (self.security_keys.clone(), self.sk_name.clone());
                button(ctx, bx, *y + em(16.0), pin_label, Look::Secondary, true, move || {
                    sb_field.set(Default::default());
                    with_sb(&sb_pg, SecureBootSection::cancel);
                    with_gpu(&gpu_pg, GpuTrialSection::cancel);
                    sk_field.set(Default::default());
                    with_sk(&sk_pg, SecurityKeysSection::cancel);
                    fde_field.set(pergola::text_edit::TextEdit::new("").secret(true));
                    with_fde(&fde_pg, DiskEncryptionSection::begin_set_pin);
                });
                bx -= em(8.0);
            }
            if st.is_pin_mode() && !busy {
                let clr_label = "Clear PIN";
                let cw = width(clr_label, type_size::SM, Weight::Medium) + em(20.0);
                bx -= cw;
                let fde_pg = self.fde.clone();
                button(ctx, bx, *y + em(16.0), clr_label, Look::Secondary, true, move || {
                    with_fde(&fde_pg, DiskEncryptionSection::request_clear_pin);
                });
                bx -= em(8.0);
            }
            if !busy {
                let rot_label = "Rotate recovery";
                let rw = width(rot_label, type_size::SM, Weight::Medium) + em(20.0);
                bx -= rw;
                let fde_pg = self.fde.clone();
                button(ctx, bx, *y + em(16.0), rot_label, Look::Secondary, true, move || {
                    with_fde(&fde_pg, DiskEncryptionSection::request_rotate_recovery);
                });
                let _ = bx;
            }
        }

        let row_y = *y + em(68.0);
        match &fde.phase {
            FdePhase::EnteringPin { error } => {
                text(
                    ctx,
                    x0 + em(16.0),
                    row_y + em(8.0),
                    "Enter new TPM Boot PIN (4-64 characters)",
                    type_size::XS,
                    Weight::Medium,
                    t.text_primary(),
                );
                let field_y = row_y + em(22.0);
                let cancel_w = width("Cancel", type_size::SM, Weight::Medium) + em(24.0);
                let save_w = width("Save PIN", type_size::SM, Weight::Medium) + em(24.0);
                let field_w = (pw - cancel_w - save_w - em(56.0)).max(em(180.0));
                let (pg1, f1) = (self.fde.clone(), self.fde_pin.clone());
                let (pg2, f2) = (self.fde.clone(), self.fde_pin.clone());
                let (pg3, f3) = (self.fde.clone(), self.fde_pin.clone());
                TextField::new(self.fde_pin.clone())
                    .placeholder("TPM Boot PIN")
                    .autofocus(true)
                    .at(x0 + em(16.0), field_y)
                    .width(field_w)
                    .on_submit(move |val| {
                        if with_fde_submit(&pg1, val) {
                            f1.set(pergola::text_edit::TextEdit::new("").secret(true));
                        }
                    })
                    .render(ctx);
                let cx = x0 + pw - em(16.0) - cancel_w;
                let sx = cx - em(8.0) - save_w;
                button(ctx, sx, field_y, "Save PIN", Look::Primary, true, move || {
                    let typed = f2.get_cloned().text().to_string();
                    if with_fde_submit(&pg2, &typed) {
                        f2.set(pergola::text_edit::TextEdit::new("").secret(true));
                    }
                });
                button(ctx, cx, field_y, "Cancel", Look::Ghost, true, move || {
                    f3.set(pergola::text_edit::TextEdit::new("").secret(true));
                    with_fde(&pg3, DiskEncryptionSection::cancel);
                });
                if let Some(err) = error {
                    text(
                        ctx,
                        x0 + em(16.0),
                        field_y + em(40.0),
                        err,
                        type_size::XS,
                        Weight::Regular,
                        t.danger_fg(),
                    );
                }
            }
            FdePhase::Busy(msg) => {
                text(ctx, x0 + em(16.0), row_y + em(6.0), msg, type_size::XS, Weight::Medium, t.text_secondary());
            }
            FdePhase::Done(Ok(msg)) => {
                text(ctx, x0 + em(16.0), row_y + em(6.0), msg, type_size::XS, Weight::Medium, t.accent_fg());
            }
            FdePhase::Done(Err(err)) => {
                text(ctx, x0 + em(16.0), row_y + em(6.0), err, type_size::XS, Weight::Regular, t.danger_fg());
            }
            FdePhase::Idle => {}
        }

        *y += card_h + em(16.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_encryption_state_machine_handles_pin_and_actions() {
        let mut s = DiskEncryptionSection::new();
        assert_eq!(s.take_wants(), vec![Want::Refresh]);
        assert!(s.summary_line().0.contains("Checking"));

        s.apply_status(Ok(FdeStatus {
            active: true,
            mode: "tpm-sealed".into(),
            nvols: 2,
            exported: false,
            has_stored_mk: true,
        }));
        assert!(s.summary_line().0.contains("tpm-sealed"));

        s.begin_set_pin();
        assert!(matches!(s.phase, FdePhase::EnteringPin { error: None }));
        assert!(!s.submit_pin("12"));
        assert!(matches!(s.phase, FdePhase::EnteringPin { error: Some(_) }));
        assert!(s.submit_pin("246810"));
        assert_eq!(
            s.take_wants(),
            vec![Want::SetPin {
                pin: "246810".into()
            }]
        );

        s.apply_action_result(Ok("PIN set".into()));
        assert_eq!(s.phase, FdePhase::Done(Ok("PIN set".into())));
        assert_eq!(s.take_wants(), vec![Want::Refresh]);

        s.request_clear_pin();
        assert_eq!(s.take_wants(), vec![Want::ClearPin]);
        s.apply_action_result(Ok("PIN cleared".into()));
        let _ = s.take_wants();

        s.request_rotate_recovery();
        assert_eq!(s.take_wants(), vec![Want::RotateRecovery]);
    }
}
