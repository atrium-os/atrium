//! Lock-screen & verification Security Keys section on Curia's Devices page
//! (`docs/spec/lock-screen.md`, `docs/spec/sigillum.md` §12).
//!
//! Manages enrolled FIDO2/CTAP2 login keys for the current user over
//! `sigillumd`'s client socket (`ListKeys`, `EnrolKey`, `RemoveKey`).

use pergola::theme::{type_size, Weight};
use pergola::view::Ctx;
use pergola::widgets::{phosphor as ph, TextField};
use pergola::{Mutable, View};
pub use sigillum_proto::client::{KeySummary, MAX_LOGIN_KEYS};

use crate::gpu_trial::{with_gpu, GpuTrialSection};
use crate::secure_boot::{with_sb, SecureBootSection};
use crate::view::{button, card, em, icon, text, width, CuriaView, Look};

/// Maximum UTF-8 byte length for a user-assigned security key label.
pub const MAX_KEY_NAME_LEN: usize = 64;

/// Validation error / interactive flow state for the Security Keys card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyPhase {
    Idle,
    Adding { error: Option<String> },
    Busy(String),
    Done(Result<String, String>),
}

/// Asynchronous requests dispatched from the Curia UI loop to `sigillumd`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    Refresh,
    Enrol { name: String },
    Remove { cred_id: Vec<u8>, name: String },
}

#[derive(Clone, Debug)]
pub struct SecurityKeysSection {
    pub status: Option<Result<Vec<KeySummary>, String>>,
    pub phase: KeyPhase,
    pub wants: Vec<Want>,
}

impl Default for SecurityKeysSection {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate a user-supplied security key name (non-empty, `<= 64` bytes,
/// no ASCII control characters).
pub fn validate_key_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a name for this security key.".into());
    }
    if trimmed.len() > MAX_KEY_NAME_LEN {
        return Err(format!(
            "Key name must be at most {MAX_KEY_NAME_LEN} bytes."
        ));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err("Key name cannot contain control characters.".into());
    }
    Ok(trimmed.to_string())
}

impl SecurityKeysSection {
    pub fn new() -> Self {
        Self {
            status: None,
            phase: KeyPhase::Idle,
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

    pub fn apply_keys(&mut self, res: Result<Vec<KeySummary>, String>) {
        self.status = Some(res);
    }

    pub fn apply_action_result(&mut self, res: Result<String, String>) {
        self.phase = KeyPhase::Done(res);
        self.refresh();
    }

    pub fn begin_add(&mut self) {
        if matches!(self.phase, KeyPhase::Busy(_)) {
            return;
        }
        if let Some(Ok(keys)) = &self.status {
            if keys.len() >= MAX_LOGIN_KEYS {
                self.phase = KeyPhase::Done(Err(format!(
                    "At most {MAX_LOGIN_KEYS} security keys can be enrolled per account."
                )));
                return;
            }
        }
        self.phase = KeyPhase::Adding { error: None };
    }

    pub fn cancel(&mut self) {
        if !matches!(self.phase, KeyPhase::Busy(_)) {
            self.phase = KeyPhase::Idle;
        }
    }

    /// Validate and dispatch [`Want::Enrol`]. Returns `true` if queued.
    pub fn submit_add(&mut self, raw_name: &str) -> bool {
        if !matches!(self.phase, KeyPhase::Adding { .. }) {
            return false;
        }
        if let Some(Ok(keys)) = &self.status {
            if keys.len() >= MAX_LOGIN_KEYS {
                self.phase = KeyPhase::Done(Err(format!(
                    "At most {MAX_LOGIN_KEYS} security keys can be enrolled per account."
                )));
                return false;
            }
        }
        match validate_key_name(raw_name) {
            Ok(name) => {
                self.phase = KeyPhase::Busy(format!(
                    "Follow the Sigillum prompt to enrol \"{name}\"…"
                ));
                self.wants.push(Want::Enrol { name });
                true
            }
            Err(err) => {
                self.phase = KeyPhase::Adding { error: Some(err) };
                false
            }
        }
    }

    /// Queue [`Want::Remove`]; `sigillumd` + `sigillum-ui` confirm with the
    /// user's passcode on the trusted sheet before deleting the key.
    pub fn request_remove(&mut self, cred_id: Vec<u8>, name: String) -> bool {
        if matches!(self.phase, KeyPhase::Busy(_)) || cred_id.is_empty() {
            return false;
        }
        self.phase = KeyPhase::Busy(format!(
            "Confirm removal of \"{name}\" with your passcode…"
        ));
        self.wants.push(Want::Remove { cred_id, name });
        true
    }

    pub fn summary_line(&self) -> (String, bool) {
        match &self.status {
            None => ("Checking enrolled security keys…".into(), false),
            Some(Err(err)) => (err.clone(), true),
            Some(Ok(keys)) if keys.is_empty() => (
                "No security keys enrolled. Add a FIDO2 key to unlock with its PIN and touch.".into(),
                false,
            ),
            Some(Ok(keys)) => (
                format!(
                    "{} security {} enrolled for sign-in and verification.",
                    keys.len(),
                    if keys.len() == 1 { "key" } else { "keys" }
                ),
                false,
            ),
        }
    }
}

pub fn with_sk(page: &Mutable<SecurityKeysSection>, f: impl FnOnce(&mut SecurityKeysSection)) {
    let mut s = page.get_cloned();
    f(&mut s);
    page.set(s);
}

fn with_sk_submit(page: &Mutable<SecurityKeysSection>, name: &str) -> bool {
    let mut s = page.get_cloned();
    let ok = s.submit_add(name);
    page.set(s);
    ok
}

fn usage_text(sign_count: u32) -> String {
    match sign_count {
        0 => "Not used yet".into(),
        1 => "Used 1 time".into(),
        n => format!("Used {n} times"),
    }
}

impl CuriaView {
    pub(crate) fn security_keys_section(&self, ctx: &mut Ctx, x0: f32, pw: f32, y: &mut f32) {
        let sk = self.security_keys.get_cloned();
        let t = ctx.theme;
        let (summary, summary_is_err) = sk.summary_line();
        let keys = match &sk.status {
            Some(Ok(list)) => list.as_slice(),
            _ => &[],
        };

        let adding = matches!(sk.phase, KeyPhase::Adding { .. });
        let busy = matches!(sk.phase, KeyPhase::Busy(_));
        let has_notice = matches!(sk.phase, KeyPhase::Busy(_) | KeyPhase::Done(_));
        let adding_err = matches!(sk.phase, KeyPhase::Adding { error: Some(_) });

        let mut extra_h = 0.0;
        if !keys.is_empty() {
            extra_h += (keys.len() as f32) * 36.0 + 4.0;
        }
        if adding {
            extra_h += if adding_err { 84.0 } else { 62.0 };
        } else if has_notice {
            extra_h += 24.0;
        }
        let card_h = em(72.0 + extra_h);

        card(ctx, x0, *y, pw, card_h);
        icon(ctx, x0 + em(16.0), *y + em(14.0), ph::KEY, 16.0, t.accent_fg());
        text(
            ctx,
            x0 + em(38.0),
            *y + em(22.0),
            "Security Keys",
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

        let at_cap = keys.len() >= MAX_LOGIN_KEYS;
        let can_add = !adding && !busy && !at_cap;
        if can_add {
            let label = "Add a security key…";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            let sk_pg = self.security_keys.clone();
            let sk_field = self.sk_name.clone();
            let sb_pg = self.secure_boot.clone();
            let sb_field = self.sb_confirm.clone();
            let gpu_pg = self.gpu_trial.clone();
            button(
                ctx,
                x0 + pw - bw - em(16.0),
                *y + em(16.0),
                label,
                Look::Secondary,
                true,
                move || {
                    // Keep <= 1 accent_fill CTA per window across Devices cards.
                    sb_field.set(Default::default());
                    with_sb(&sb_pg, SecureBootSection::cancel);
                    with_gpu(&gpu_pg, GpuTrialSection::cancel);
                    sk_field.set(Default::default());
                    with_sk(&sk_pg, SecurityKeysSection::begin_add);
                },
            );
        }

        let mut row_y = *y + em(66.0);
        for k in keys {
            let icon_y = row_y + em(10.0);
            icon(ctx, x0 + em(16.0), icon_y, ph::KEY, 14.0, t.text_secondary());
            text(
                ctx,
                x0 + em(38.0),
                row_y + em(16.0),
                &k.name,
                type_size::SM,
                Weight::Medium,
                t.text_primary(),
            );
            let nw = width(&k.name, type_size::SM, Weight::Medium);
            let meta = usage_text(k.sign_count);
            text(
                ctx,
                x0 + em(48.0) + nw,
                row_y + em(16.0),
                &meta,
                type_size::XS,
                Weight::Regular,
                t.text_tertiary(),
            );
            let rm_label = "Remove";
            let rw = width(rm_label, type_size::SM, Weight::Medium) + em(24.0);
            let pg = self.security_keys.clone();
            let cred_id = k.cred_id.clone();
            let name = k.name.clone();
            button(
                ctx,
                x0 + pw - rw - em(16.0),
                row_y + em(2.0),
                rm_label,
                Look::Secondary,
                !busy,
                move || {
                    with_sk(&pg, |s| {
                        s.request_remove(cred_id.clone(), name.clone());
                    });
                },
            );
            row_y += em(36.0);
        }
        if !keys.is_empty() {
            row_y += em(4.0);
        }

        match &sk.phase {
            KeyPhase::Adding { error } => {
                text(
                    ctx,
                    x0 + em(16.0),
                    row_y + em(8.0),
                    "Name this security key (you will confirm with your passcode and touch the key)",
                    type_size::XS,
                    Weight::Medium,
                    t.text_primary(),
                );
                let field_y = row_y + em(22.0);
                let cancel_w = width("Cancel", type_size::SM, Weight::Medium) + em(24.0);
                let enrol_w = width("Enrol key", type_size::SM, Weight::Medium) + em(24.0);
                let field_w = (pw - cancel_w - enrol_w - em(56.0)).max(em(180.0));
                let (pg1, f1) = (self.security_keys.clone(), self.sk_name.clone());
                let (pg2, f2) = (self.security_keys.clone(), self.sk_name.clone());
                let (pg3, f3) = (self.security_keys.clone(), self.sk_name.clone());
                TextField::new(self.sk_name.clone())
                    .placeholder("e.g. Blue YubiKey")
                    .autofocus(true)
                    .at(x0 + em(16.0), field_y)
                    .width(field_w)
                    .on_submit(move |val| {
                        if with_sk_submit(&pg1, val) {
                            f1.set(Default::default());
                        }
                    })
                    .render(ctx);
                let cx = x0 + pw - em(16.0) - cancel_w;
                let ex = cx - em(8.0) - enrol_w;
                button(ctx, ex, field_y, "Enrol key", Look::Primary, true, move || {
                    let typed = f2.get_cloned().text().to_string();
                    if with_sk_submit(&pg2, &typed) {
                        f2.set(Default::default());
                    }
                });
                button(ctx, cx, field_y, "Cancel", Look::Ghost, true, move || {
                    f3.set(Default::default());
                    with_sk(&pg3, SecurityKeysSection::cancel);
                });
                if let Some(err) = error {
                    text(
                        ctx,
                        x0 + em(16.0),
                        field_y + em(44.0),
                        err,
                        type_size::XS,
                        Weight::Regular,
                        t.danger_fg(),
                    );
                }
            }
            KeyPhase::Busy(msg) => {
                text(
                    ctx,
                    x0 + em(16.0),
                    row_y + em(10.0),
                    msg,
                    type_size::XS,
                    Weight::Regular,
                    t.text_secondary(),
                );
            }
            KeyPhase::Done(Ok(msg)) => {
                text(
                    ctx,
                    x0 + em(16.0),
                    row_y + em(10.0),
                    msg,
                    type_size::XS,
                    Weight::Medium,
                    t.accent_fg(),
                );
            }
            KeyPhase::Done(Err(err)) => {
                text(
                    ctx,
                    x0 + em(16.0),
                    row_y + em(10.0),
                    err,
                    type_size::XS,
                    Weight::Regular,
                    t.danger_fg(),
                );
            }
            KeyPhase::Idle => {}
        }

        *y += card_h + em(12.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_name_validation_accepts_labels_and_refuses_bad_input() {
        assert_eq!(validate_key_name("  Blue YubiKey  "), Ok("Blue YubiKey".into()));
        assert!(validate_key_name("").is_err());
        assert!(validate_key_name("   ").is_err());
        assert!(validate_key_name("bad\nname").is_err());
        assert!(validate_key_name(&"k".repeat(MAX_KEY_NAME_LEN + 1)).is_err());
        assert_eq!(
            validate_key_name(&"k".repeat(MAX_KEY_NAME_LEN)),
            Ok("k".repeat(MAX_KEY_NAME_LEN))
        );
    }

    #[test]
    fn security_keys_state_machine_enforces_cap_and_emits_wants() {
        let mut s = SecurityKeysSection::new();
        assert_eq!(s.take_wants(), vec![Want::Refresh]);

        s.apply_keys(Ok(vec![KeySummary {
            cred_id: vec![1, 2, 3],
            name: "Backup Key".into(),
            sign_count: 2,
        }]));
        s.begin_add();
        assert_eq!(s.phase, KeyPhase::Adding { error: None });
        assert!(!s.submit_add("  "));
        assert!(matches!(s.phase, KeyPhase::Adding { error: Some(_) }));
        assert!(s.submit_add("Desk YubiKey"));
        assert!(matches!(s.phase, KeyPhase::Busy(_)));
        assert_eq!(
            s.take_wants(),
            vec![Want::Enrol {
                name: "Desk YubiKey".into()
            }]
        );

        s.apply_action_result(Ok("Enrolled \"Desk YubiKey\".".into()));
        assert_eq!(
            s.phase,
            KeyPhase::Done(Ok("Enrolled \"Desk YubiKey\".".into()))
        );
        assert_eq!(s.take_wants(), vec![Want::Refresh]);

        assert!(s.request_remove(vec![1, 2, 3], "Backup Key".into()));
        assert_eq!(
            s.take_wants(),
            vec![Want::Remove {
                cred_id: vec![1, 2, 3],
                name: "Backup Key".into()
            }]
        );

        s.apply_action_result(Ok("Removed \"Backup Key\".".into()));
        let full: Vec<KeySummary> = (0..MAX_LOGIN_KEYS)
            .map(|i| KeySummary {
                cred_id: vec![i as u8 + 1],
                name: format!("Key {i}"),
                sign_count: 0,
            })
            .collect();
        s.apply_keys(Ok(full));
        s.begin_add();
        assert!(matches!(s.phase, KeyPhase::Done(Err(_))));
        assert!(s.take_wants().contains(&Want::Refresh));
    }
}
