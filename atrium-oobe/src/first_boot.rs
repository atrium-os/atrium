//! Mode 3 — First-Boot Encryption & Recovery Key OOBE
//! (`atrium-oobe --first-boot [--oobe-file PATH] [--demo]`).
//!
//! Implements `docs/spec/conditor.md` §6.2 and
//! `docs/design/atrium-visual-language.md` §14.4, §15, & §17:
//! - Non-themeable trusted surface on fullscreen `bg_window()` with
//!   `text_auto_on()` (consistent with `vestibulum`), `AppMark(LOCK_KEY, "Atrium Setup")`,
//!   and a centered elevated stone card (`<= 1` `accent_fill` CTA, `< 600` ops,
//!   `<= 7` font atlas pages using `MONO 13 pt`).
//! - Step A — Passcode & Confirmation (`TextField` with `secret(true)`, length
//!   and strength feedback, TPM 2.0 Tier `T`/`M`/`N` status badge with an
//!   honest warning on Tier N).
//! - Step B — `RecoveryKeyCard` displaying the freshly generated 6×5 Crockford
//!   base-32 code from `ostiarius::recovery::RecoverySecret::generate()`, with
//!   reveal/mask, valid `SEAL_CHECK` checksum badge, Copy / Save to file / Print
//!   hooks, and a mandatory confirmation gate blocking `"Finish & Seal Vault"`
//!   until confirmed.
//! - On completion: invokes `ostiarius::Ostiarius::create_with_recovery_code`
//!   (or clean mock in `--demo`), scrubs passcode memory, removes
//!   `/var/db/atrium/oobe-pending.toml`, and hands off cleanly to `vestibulum`.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use std::time::Duration;

use atrium_chrome::{
    truncate_to_width, AppMark, RecoveryConfirmMode, RecoveryKeyCard, RecoveryKeyCardState,
    APP_MARK_SIZE,
};
use fresco_protocol::{WindowHints, WmRole};
use ostiarius::recovery::{
    decode_recovery_code, derive_recovery_key_from_code, fill_random, zeroize_bytes, RecoveryCode,
    RecoverySecret, MAX_CODE_INPUT_BYTES, RECOVERY_KEY_LEN,
};
use ostiarius::{JaildLauncher, Ostiarius};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Semantic, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::phosphor;
use pergola::window::{SizeSpec, StepResult, WindowDesc};
use pergola::{App, Button, Color, Mutable, TextField, TextStyle};

use crate::gpu_trial_sheet::open_oobe_window;
use crate::oobe_config::{
    is_valid_username, read_oobe_pending, remove_oobe_pending, OobePendingConfig, TpmTier,
    DEFAULT_OOBE_PENDING_PATH,
};

/// Default fullscreen viewport width when `frescod` does not report display info.
pub const DEFAULT_WIN_W: u32 = 1280;
/// Default fullscreen viewport height when `frescod` does not report display info.
pub const DEFAULT_WIN_H: u32 = 720;

/// Centered stone card width in logical points (fits cleanly in 1024×768 and 1280×720).
pub const CARD_W: f32 = 640.0;
/// Centered stone card height in logical points.
pub const CARD_H: f32 = 476.0;

/// Minimum required passcode length in characters.
pub const MIN_PASSCODE_LEN: usize = 8;
/// Hard upper bound on passcode length in bytes.
pub const MAX_PASSCODE_LEN: usize = 256;

/// Active step in the First-Boot OOBE wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OobeStep {
    /// Step A: Passcode creation, confirmation, and TPM 2.0 tier status.
    Passcode,
    /// Step B: Mandatory `RecoveryKeyCard` display, save/print hooks, and seal.
    RecoveryKey,
}

/// Strength classification for the user's chosen passcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasscodeStrength {
    Empty,
    TooShort,
    Weak,
    Fair,
    Good,
    Strong,
}

impl PasscodeStrength {
    pub fn label(self) -> &'static str {
        match self {
            PasscodeStrength::Empty => "Enter a passcode (at least 8 characters)",
            PasscodeStrength::TooShort => "Too short — minimum 8 characters required",
            PasscodeStrength::Weak => "Weak — add uppercase, digits, or symbols",
            PasscodeStrength::Fair => "Fair — consider a longer passphrase",
            PasscodeStrength::Good => "Good passcode strength",
            PasscodeStrength::Strong => "Strong passcode",
        }
    }
}

/// Result of validating the passcode + confirmation fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasscodeValidation {
    pub strength: PasscodeStrength,
    pub is_valid: bool,
    pub feedback: String,
}

/// Validate a passcode and its confirmation against `ostiarius` requirements.
pub fn validate_passcode(passcode: &str, confirm: &str) -> PasscodeValidation {
    if passcode.is_empty() {
        return PasscodeValidation {
            strength: PasscodeStrength::Empty,
            is_valid: false,
            feedback: PasscodeStrength::Empty.label().to_string(),
        };
    }
    if passcode.len() > MAX_PASSCODE_LEN {
        return PasscodeValidation {
            strength: PasscodeStrength::Weak,
            is_valid: false,
            feedback: format!("Passcode exceeds {MAX_PASSCODE_LEN} bytes"),
        };
    }
    if passcode.bytes().any(|b| b == 0 || (b < 0x20 && b != b'\t')) {
        return PasscodeValidation {
            strength: PasscodeStrength::Weak,
            is_valid: false,
            feedback: "Passcode must not contain control characters".to_string(),
        };
    }

    let char_count = passcode.chars().count();
    if char_count < MIN_PASSCODE_LEN {
        return PasscodeValidation {
            strength: PasscodeStrength::TooShort,
            is_valid: false,
            feedback: format!(
                "{char_count}/{MIN_PASSCODE_LEN} characters — minimum {MIN_PASSCODE_LEN} required"
            ),
        };
    }

    let has_lower = passcode.chars().any(|c| c.is_ascii_lowercase());
    let has_upper = passcode.chars().any(|c| c.is_ascii_uppercase());
    let has_digit = passcode.chars().any(|c| c.is_ascii_digit());
    let has_symbol = passcode
        .chars()
        .any(|c| !c.is_ascii_alphanumeric() && !c.is_control());
    let classes = usize::from(has_lower)
        + usize::from(has_upper)
        + usize::from(has_digit)
        + usize::from(has_symbol);

    let strength = if char_count >= 16 || (char_count >= 12 && classes >= 3) {
        PasscodeStrength::Strong
    } else if char_count >= 10 && classes >= 2 {
        PasscodeStrength::Good
    } else if classes >= 2 {
        PasscodeStrength::Fair
    } else {
        PasscodeStrength::Weak
    };

    if confirm.is_empty() {
        return PasscodeValidation {
            strength,
            is_valid: false,
            feedback: format!("{} · Re-enter passcode to confirm", strength.label()),
        };
    }

    if passcode != confirm {
        return PasscodeValidation {
            strength,
            is_valid: false,
            feedback: "Passcodes do not match".to_string(),
        };
    }

    PasscodeValidation {
        strength,
        is_valid: true,
        feedback: format!("{} · Passcodes match", strength.label()),
    }
}

/// Pluggable enrollment, recovery & handoff backend seam for Mode 3 / CLI modes.
pub trait OobeEnrollmentBackend: Send + Sync {
    /// Seal the primary user's Arca vault using `passcode` and the 6×5
    /// Crockford `recovery_code` (invoking `ostiarius::create_with_recovery_code`
    /// in production).
    fn seal_vault(
        &self,
        username: &str,
        passcode: &str,
        recovery_code: &str,
    ) -> Result<(), String>;

    /// Recover a user's Arca vault using a 6×5 Crockford `recovery_code` and
    /// rotate the vault passcode to `new_passcode` (invoking
    /// `ostiarius::recover_with_code` in production).
    fn recover_vault(
        &self,
        username: &str,
        recovery_code: &str,
        new_passcode: &str,
    ) -> Result<(), String>;

    /// Hand off to `vestibulum` once the vault is sealed and `oobe-pending.toml`
    /// has been cleared.
    fn handoff_to_vestibulum(&self) -> Result<(), String>;
}

/// Production enrollment backend invoking `ostiarius::Ostiarius::create_with_recovery_code`
/// / `recover_with_code` and handing off cleanly to `vestibulum`.
pub struct OstiariusEnrollmentBackend {
    arca_socket: PathBuf,
    broker_socket: String,
    boot_vestibulum: bool,
}

impl OstiariusEnrollmentBackend {
    pub fn from_env() -> Self {
        let arca_socket = std::env::var("ARCA_SOCKET")
            .unwrap_or_else(|_| "/atrium/sockets/arca/arcad.sock".to_string());
        let broker_socket = std::env::var("BROKER_SOCK")
            .unwrap_or_else(|_| JaildLauncher::default().broker_sock);
        let boot_vestibulum = std::env::var_os("ATRIUM_OOBE_BOOT_VESTIBULUM").is_some();
        Self {
            arca_socket: PathBuf::from(arca_socket),
            broker_socket,
            boot_vestibulum,
        }
    }

    /// The machine stopped between making the person's store and removing the
    /// marker: they have their passcode and saw their recovery key, and a second
    /// store is refused. Do what was left and answer true.
    fn finish_interrupted(&self, username: &str, marker: &Path) -> Result<bool, String> {
        let link = arcad::client::VestibulumLink::new(&self.arca_socket);
        if !link.has_store(username).map_err(|e| format!("ask Arca about {username}: {e:?}"))? {
            return Ok(false);
        }
        eprintln!("atrium-oobe: {username} already has a passcode: removing the first-boot marker");
        if let Err(e) = maybe_import_fde_master_key(&self.arca_socket) {
            eprintln!("atrium-oobe: {e}");
        }
        remove_oobe_pending(marker).map_err(|e| format!("remove {}: {e}", marker.display()))?;
        Ok(true)
    }

    fn make_ostiarius(&self) -> Ostiarius<JaildLauncher> {
        let launcher = JaildLauncher {
            broker_sock: self.broker_socket.clone(),
        };
        Ostiarius::new(launcher).with_arca(&self.arca_socket)
    }
}

impl OobeEnrollmentBackend for OstiariusEnrollmentBackend {
    fn seal_vault(
        &self,
        username: &str,
        passcode: &str,
        recovery_code: &str,
    ) -> Result<(), String> {
        let ost = self.make_ostiarius();
        ost.create_with_recovery_code(username, passcode, recovery_code)?;
        let _ = maybe_import_fde_master_key(&self.arca_socket)?;
        Ok(())
    }

    fn recover_vault(
        &self,
        username: &str,
        recovery_code: &str,
        new_passcode: &str,
    ) -> Result<(), String> {
        let ost = self.make_ostiarius();
        ost.recover_with_code(username, recovery_code, new_passcode)
    }

    fn handoff_to_vestibulum(&self) -> Result<(), String> {
        if self.boot_vestibulum {
            let mut ost = self.make_ostiarius();
            let _ = ost.boot()?;
        }
        Ok(())
    }
}

/// Read `kern.tessera.fde_active == 1` on FreeBSD (`false` on other hosts).
pub fn kernel_tessera_fde_active() -> bool {
    #[cfg(target_os = "freebsd")]
    {
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: NUL-terminated static sysctl name and valid stack buffer `val` of size `len`.
        let rc = unsafe {
            libc::sysctlbyname(
                b"kern.tessera.fde_active\0".as_ptr().cast(),
                (&mut val as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        rc == 0 && val == 1
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        false
    }
}

/// Idempotently import the active Tessera FDE master key from kernel keyring
/// into Arca during first-boot sealing (`docs/spec/tessera-fde.md`).
pub fn maybe_import_fde_master_key_with(
    arca_socket: &Path,
    is_active: impl FnOnce() -> bool,
) -> Result<bool, String> {
    if !is_active() {
        return Ok(false);
    }
    let mut client = atrium_fde::ArcaFdeClient::connect(arca_socket)
        .map_err(|e| format!("connect arca FDE socket {}: {e}", arca_socket.display()))?;
    client
        .import_once()
        .map_err(|e| format!("arcad FDE_IMPORT failed: {e}"))
}

/// Production FDE master-key import check reading `kern.tessera.fde_active`.
pub fn maybe_import_fde_master_key(arca_socket: &Path) -> Result<bool, String> {
    maybe_import_fde_master_key_with(arca_socket, kernel_tessera_fde_active)
}

/// Recorded enrollment invocation for `--demo` and unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoSealRecord {
    pub username: String,
    pub passcode_len: usize,
    pub recovery_code_valid: bool,
    pub derived_key_len: usize,
    pub handoff_called: bool,
}

/// Recorded recovery invocation for `--demo` and unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoRecoverRecord {
    pub username: String,
    pub new_passcode_len: usize,
    pub recovery_code_valid: bool,
    pub derived_key_len: usize,
}

fn ct_eq_key(a: &[u8; RECOVERY_KEY_LEN], b: &[u8; RECOVERY_KEY_LEN]) -> bool {
    let mut diff = 0u8;
    for i in 0..RECOVERY_KEY_LEN {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Clean in-memory mock enrollment backend for `--demo` and headless tests.
///
/// Exercises the real `ostiarius::recovery::derive_recovery_key_from_code`
/// 16 B -> 32 B HKDF-SHA256 derivation without requiring a live `arcad` socket.
#[derive(Default)]
pub struct DemoEnrollmentBackend {
    record: Mutex<Option<DemoSealRecord>>,
    recover_record: Mutex<Option<DemoRecoverRecord>>,
    sealed_key: Mutex<Option<(String, [u8; RECOVERY_KEY_LEN])>>,
}

impl Drop for DemoEnrollmentBackend {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sealed_key.lock() {
            if let Some((_, ref mut key_bytes)) = *guard {
                zeroize_bytes(key_bytes);
            }
            *guard = None;
        }
    }
}

impl DemoEnrollmentBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self) -> Option<DemoSealRecord> {
        self.record.lock().ok().and_then(|g| g.clone())
    }

    pub fn recover_record(&self) -> Option<DemoRecoverRecord> {
        self.recover_record.lock().ok().and_then(|g| g.clone())
    }
}

impl OobeEnrollmentBackend for DemoEnrollmentBackend {
    fn seal_vault(
        &self,
        username: &str,
        passcode: &str,
        recovery_code: &str,
    ) -> Result<(), String> {
        if username.is_empty() || passcode.is_empty() {
            return Err("user and passcode must be non-empty".into());
        }
        let key = derive_recovery_key_from_code(recovery_code)
            .map_err(|e| format!("invalid recovery code: {e}"))?;
        let mut key_bytes = *key.as_bytes();
        let derived_key_len = key_bytes.len();
        drop(key);

        if let Ok(mut g) = self.sealed_key.lock() {
            if let Some((_, ref mut prev)) = *g {
                zeroize_bytes(prev);
            }
            *g = Some((username.to_string(), key_bytes));
        }
        zeroize_bytes(&mut key_bytes);
        if let Ok(mut g) = self.record.lock() {
            *g = Some(DemoSealRecord {
                username: username.to_string(),
                passcode_len: passcode.len(),
                recovery_code_valid: true,
                derived_key_len,
                handoff_called: false,
            });
        }
        Ok(())
    }

    fn recover_vault(
        &self,
        username: &str,
        recovery_code: &str,
        new_passcode: &str,
    ) -> Result<(), String> {
        if username.is_empty() || new_passcode.is_empty() {
            return Err("user and new passcode must be non-empty".into());
        }
        let key = derive_recovery_key_from_code(recovery_code)
            .map_err(|e| format!("invalid recovery code: {e}"))?;
        let derived_key_len = key.as_bytes().len();

        if let Ok(g) = self.sealed_key.lock() {
            if let Some((ref sealed_user, ref sealed_bytes)) = *g {
                if sealed_user != username {
                    return Err("recovery user does not match sealed vault".into());
                }
                if !ct_eq_key(sealed_bytes, key.as_bytes()) {
                    return Err("recovery key does not match sealed vault".into());
                }
            }
        }
        drop(key);

        if let Ok(mut g) = self.recover_record.lock() {
            *g = Some(DemoRecoverRecord {
                username: username.to_string(),
                new_passcode_len: new_passcode.len(),
                recovery_code_valid: true,
                derived_key_len,
            });
        }
        Ok(())
    }

    fn handoff_to_vestibulum(&self) -> Result<(), String> {
        if let Ok(mut g) = self.record.lock() {
            if let Some(rec) = g.as_mut() {
                rec.handoff_called = true;
            }
        }
        Ok(())
    }
}

/// Pluggable hooks for `RecoveryKeyCard`'s Copy / Save to file / Print buttons.
pub trait RecoveryActionHooks: Send + Sync {
    fn copy_code(&self, code: &str) -> Result<String, String>;
    fn save_code_to_file(&self, username: &str, code: &str) -> Result<String, String>;
    fn print_code(&self, username: &str, code: &str) -> Result<String, String>;
}

/// Default production hooks:
/// - Copy and Print: neither service runs before the first sign-in, and the
///   answer says so: a key someone believes they kept is lost with it.
/// - Save to file: writes a mode `0600`, `O_EXCL`/`O_NOFOLLOW` recovery file
///   inside a specified directory (`$ATRIUM_RECOVERY_SAVE_DIR`, never a
///   predictable path in `/tmp`).
pub struct DefaultRecoveryHooks {
    save_dir: Option<PathBuf>,
}

impl DefaultRecoveryHooks {
    pub fn from_env() -> Self {
        let save_dir = std::env::var_os("ATRIUM_RECOVERY_SAVE_DIR").map(PathBuf::from);
        Self { save_dir }
    }

    pub fn with_save_dir(dir: PathBuf) -> Self {
        Self {
            save_dir: Some(dir),
        }
    }
}

impl RecoveryActionHooks for DefaultRecoveryHooks {
    fn copy_code(&self, code: &str) -> Result<String, String> {
        if decode_recovery_code(code).is_err() {
            return Err("cannot copy invalid recovery code".into());
        }
        Ok("There is no clipboard before you sign in. Write the key down.".into())
    }

    fn save_code_to_file(&self, username: &str, code: &str) -> Result<String, String> {
        if decode_recovery_code(code).is_err() {
            return Err("cannot save invalid recovery code".into());
        }
        let Some(dir) = &self.save_dir else {
            return Ok(
                "The key can't be saved to a drive before you sign in. Write it down.".into(),
            );
        };
        let mut nonce = [0u8; 6];
        fill_random(&mut nonce).map_err(|e| format!("random filename: {e}"))?;
        let mut hex = String::with_capacity(12);
        for b in nonce {
            hex.push_str(&format!("{b:02x}"));
        }
        let safe_user: String = username
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
            .take(32)
            .collect();
        let file_name = format!(
            "atrium-recovery-{}-{hex}.txt",
            if safe_user.is_empty() {
                "user"
            } else {
                &safe_user
            }
        );
        let path = dir.join(&file_name);

        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("create recovery file: {e}"))?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 recovery file: {e}"))?;
        let mut content = format!(
            "Atrium OS Recovery Key\nAccount: {username}\nCode:    {code}\n"
        );
        let write_res = f
            .write_all(content.as_bytes())
            .and_then(|()| f.sync_all());
        // SAFETY: zeroing UTF-8 bytes with ASCII NUL preserves valid UTF-8 before drop.
        unsafe {
            zeroize_bytes(content.as_bytes_mut());
        }
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&path);
            return Err(format!("write recovery file: {e}"));
        }
        Ok(format!("Saved recovery key (0600) to {file_name}"))
    }

    fn print_code(&self, _username: &str, code: &str) -> Result<String, String> {
        if decode_recovery_code(code).is_err() {
            return Err("cannot print invalid recovery code".into());
        }
        Ok("There is no printer before you sign in. Write the key down.".into())
    }
}

/// Shared reactive controller for [`FirstBootOobeView`].
#[derive(Clone)]
pub struct FirstBootController {
    pub config: OobePendingConfig,
    pub oobe_file: Option<PathBuf>,
    pub step: Mutable<OobeStep>,
    pub passcode: Mutable<TextEdit>,
    pub confirm_passcode: Mutable<TextEdit>,
    pub card_state: RecoveryKeyCardState,
    pub confirm_mode: RecoveryConfirmMode,
    pub recovery_code: Arc<RecoveryCode>,
    pub checksum_valid: bool,
    pub action_feedback: Mutable<String>,
    pub error_message: Mutable<String>,
    pub completed: Mutable<bool>,
    pub viewport_w: Mutable<f32>,
    pub viewport_h: Mutable<f32>,
    backend: Arc<dyn OobeEnrollmentBackend>,
    hooks: Arc<dyn RecoveryActionHooks>,
}

impl FirstBootController {
    /// Construct a controller with a freshly generated 6×5 Crockford recovery code
    /// from `ostiarius::recovery::RecoverySecret::generate()`.
    pub fn new(
        config: OobePendingConfig,
        oobe_file: Option<PathBuf>,
        backend: Arc<dyn OobeEnrollmentBackend>,
        hooks: Arc<dyn RecoveryActionHooks>,
        dirty: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let secret = RecoverySecret::generate()
            .map_err(|e| format!("failed to generate recovery key: {e}"))?;
        let code = secret.encode_code();
        drop(secret);
        let checksum_valid = decode_recovery_code(code.as_str()).is_ok();

        Ok(Self {
            config,
            oobe_file,
            step: Mutable::with_dirty(OobeStep::Passcode, Arc::clone(&dirty)),
            passcode: Mutable::with_dirty(TextEdit::default().secret(true), Arc::clone(&dirty)),
            confirm_passcode: Mutable::with_dirty(
                TextEdit::default().secret(true),
                Arc::clone(&dirty),
            ),
            card_state: RecoveryKeyCardState::with_dirty(Arc::clone(&dirty)),
            confirm_mode: RecoveryConfirmMode::Checkbox,
            recovery_code: Arc::new(code),
            checksum_valid,
            action_feedback: Mutable::with_dirty(String::new(), Arc::clone(&dirty)),
            error_message: Mutable::with_dirty(String::new(), Arc::clone(&dirty)),
            completed: Mutable::with_dirty(false, Arc::clone(&dirty)),
            viewport_w: Mutable::with_dirty(DEFAULT_WIN_W as f32, Arc::clone(&dirty)),
            viewport_h: Mutable::with_dirty(DEFAULT_WIN_H as f32, dirty),
            backend,
            hooks,
        })
    }

    /// Current passcode validation state.
    pub fn passcode_validation(&self) -> PasscodeValidation {
        let p = self.passcode.get_cloned();
        let c = self.confirm_passcode.get_cloned();
        validate_passcode(p.text(), c.text())
    }

    /// Whether the mandatory `RecoveryKeyCard` confirmation gate is satisfied.
    pub fn is_recovery_confirmed(&self) -> bool {
        self.checksum_valid
            && self
                .card_state
                .is_confirmed(self.recovery_code.as_str(), self.confirm_mode)
    }

    /// Advance from Step A to Step B if passcode validation passes.
    pub fn advance_to_recovery(&self) {
        let v = self.passcode_validation();
        if !v.is_valid {
            self.error_message.set(v.feedback);
            return;
        }
        self.error_message.set(String::new());
        self.step.set(OobeStep::RecoveryKey);
    }

    /// Return from Step B to Step A.
    pub fn back_to_passcode(&self) {
        self.error_message.set(String::new());
        self.step.set(OobeStep::Passcode);
    }

    /// Trigger the `RecoveryKeyCard` Copy hook.
    pub fn trigger_copy(&self) {
        match self.hooks.copy_code(self.recovery_code.as_str()) {
            Ok(msg) => self.action_feedback.set(msg),
            Err(e) => self.error_message.set(e),
        }
    }

    /// Trigger the `RecoveryKeyCard` Save-to-file hook.
    pub fn trigger_save(&self) {
        match self
            .hooks
            .save_code_to_file(&self.config.username, self.recovery_code.as_str())
        {
            Ok(msg) => self.action_feedback.set(msg),
            Err(e) => self.error_message.set(e),
        }
    }

    /// Trigger the `RecoveryKeyCard` Print hook.
    pub fn trigger_print(&self) {
        match self
            .hooks
            .print_code(&self.config.username, self.recovery_code.as_str())
        {
            Ok(msg) => self.action_feedback.set(msg),
            Err(e) => self.error_message.set(e),
        }
    }

    /// Execute final vault sealing, clean up `oobe-pending.toml`, scrub secret
    /// passcode buffers, and hand off to `vestibulum`.
    ///
    /// Hard-gated on passcode validity AND `RecoveryKeyCard` confirmation!
    pub fn finish_and_seal(&self) {
        if self.completed.get() {
            return;
        }
        let v = self.passcode_validation();
        if !v.is_valid {
            self.error_message.set(v.feedback);
            return;
        }
        if !self.is_recovery_confirmed() {
            self.error_message
                .set("Confirm that you have saved your recovery key before sealing.".into());
            return;
        }

        let mut pass_buf = self.passcode.get_cloned().text().to_string();
        let seal_result = self.backend.seal_vault(
            &self.config.username,
            &pass_buf,
            self.recovery_code.as_str(),
        );
        // SAFETY: overwriting UTF-8 buffer with NUL bytes preserves valid UTF-8 before drop.
        unsafe {
            zeroize_bytes(pass_buf.as_bytes_mut());
        }
        drop(pass_buf);

        if let Err(e) = seal_result {
            self.error_message.set(format!("Vault setup failed: {e}"));
            return;
        }

        // Scrub live secret TextEdit buffers immediately after sealing.
        self.passcode.set(TextEdit::default().secret(true));
        self.confirm_passcode.set(TextEdit::default().secret(true));

        if let Some(path) = &self.oobe_file {
            if let Err(e) = remove_oobe_pending(path) {
                self.error_message
                    .set(format!("Vault sealed, but could not clear OOBE marker: {e}"));
                return;
            }
        }

        if let Err(e) = self.backend.handoff_to_vestibulum() {
            self.error_message
                .set(format!("Vault sealed, handoff warning: {e}"));
            return;
        }

        self.error_message.set(String::new());
        self.completed.set(true);
    }
}

/// Exported button & card geometry for layout verification and hit-testing.
#[derive(Debug, Clone, Copy)]
pub struct FirstBootLayout {
    pub card: Rect,
    pub step_a_continue: Rect,
    pub step_b_back: Rect,
    pub step_b_finish: Rect,
    pub recovery_card: Rect,
}

/// Compute centered card and action button coordinates for `(win_w, win_h)`.
pub fn first_boot_layout(win_w: f32, win_h: f32) -> FirstBootLayout {
    let card_w = CARD_W.min((win_w - 2.0 * space::LG).max(480.0));
    let card_h = CARD_H.min((win_h - 104.0).max(420.0));
    let card_x = ((win_w - card_w) * 0.5).max(0.0).floor();
    let card_y = ((win_h - card_h) * 0.5 + 14.0).max(52.0).floor();
    let card = Rect::new(card_x, card_y, card_w, card_h);

    let pad = space::LG; // 24 px
    let inner_x = card_x + pad;
    let inner_w = card_w - 2.0 * pad;
    let btn_h = 32.0;
    let btn_y = card_y + card_h - pad - btn_h;

    let continue_w = 216.0;
    let step_a_continue = Rect::new(inner_x + inner_w - continue_w, btn_y, continue_w, btn_h);

    let back_w = 96.0;
    let finish_w = 188.0;
    let step_b_back = Rect::new(inner_x, btn_y, back_w, btn_h);
    let step_b_finish = Rect::new(inner_x + inner_w - finish_w, btn_y, finish_w, btn_h);

    let recovery_card = Rect::new(inner_x, card_y + pad + 64.0, inner_w, 0.0);

    FirstBootLayout {
        card,
        step_a_continue,
        step_b_back,
        step_b_finish,
        recovery_card,
    }
}

/// Alpha-blend `fg` at `alpha` over `bg` for Rev. 2 contrast pills.
fn tint_over(fg: Color, alpha: f32, bg: Color) -> Color {
    let a = alpha.clamp(0.0, 1.0);
    Color::rgba(
        fg.r * a + bg.r * (1.0 - a),
        fg.g * a + bg.g * (1.0 - a),
        fg.b * a + bg.b * (1.0 - a),
        1.0,
    )
}

/// Trusted First-Boot Encryption & Recovery Key OOBE view.
#[derive(Clone)]
pub struct FirstBootOobeView {
    pub ctrl: FirstBootController,
}

impl FirstBootOobeView {
    pub fn new(ctrl: FirstBootController) -> Self {
        Self { ctrl }
    }

    fn render_tpm_badge(&self, ctx: &mut Ctx, t: Semantic, right_x: f32, y: f32) {
        let tier = self.ctrl.config.tpm_tier;
        let (icon, fg) = match tier {
            TpmTier::T | TpmTier::M => (phosphor::SHIELD_CHECK, t.success_fg()),
            TpmTier::N => (phosphor::WARNING, t.warning_fg()),
        };
        let bg = tint_over(fg, 0.10, t.bg_canvas());
        let ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: fg,
        };
        let lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: fg,
        };
        let ic_s = icon.to_string();
        let lbl_s = tier.short_label();
        let im = Node::measure_text(&ic_s, &ic_st);
        let lm = Node::measure_text(lbl_s, &lbl_st);
        let pill_h = 22.0;
        let pill_w = (space::XS + im.w + space::XXS + lm.w + space::XS).ceil();
        let px = right_x - pill_w;

        ctx.add(Node::Rect {
            rect: Rect::new(px, y, pill_w, pill_h),
            fill: bg,
            radius: radius::PILL,
        });
        ctx.add(Node::Text {
            rect: Rect::new(px + space::XS, y + (pill_h - im.h) * 0.5, im.w, im.h),
            content: ic_s,
            style: ic_st,
        });
        ctx.add(Node::Text {
            rect: Rect::new(
                px + space::XS + im.w + space::XXS,
                y + (pill_h - lm.h) * 0.5,
                lm.w,
                lm.h,
            ),
            content: lbl_s.into(),
            style: lbl_st,
        });
    }

    fn render_step_passcode(&self, ctx: &mut Ctx, t: Semantic, layout: FirstBootLayout) {
        let pad = space::LG;
        let inner_x = layout.card.x() + pad;
        let inner_w = layout.card.w() - 2.0 * pad;
        let mut y = layout.card.y() + pad;

        // Card header: title + TPM 2.0 Tier badge.
        let heading_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::MD,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let heading = "Protect Your Vault";
        let hm = Node::measure_text(heading, &heading_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, hm.w, hm.h),
            content: heading.into(),
            style: heading_st,
        });
        self.render_tpm_badge(ctx, t, inner_x + inner_w, y - 2.0);

        y += hm.h + space::XS;

        // Account line with MONO 13 pt username token.
        let acct_prefix = "Account: ";
        let sub_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let pm = Node::measure_text(acct_prefix, &sub_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, pm.w, pm.h),
            content: acct_prefix.into(),
            style: sub_st.clone(),
        });
        let user_st = TextStyle {
            family: font::MONO.into(),
            size: type_size::SM,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let user_tok = &self.ctrl.config.username;
        let um = Node::measure_text(user_tok, &user_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x + pm.w, y, um.w, um.h),
            content: user_tok.clone(),
            style: user_st,
        });

        let rest = match &self.ctrl.config.work_persona {
            Some(wp) => format!(
                " ({}) · Personal + {} personas",
                self.ctrl.config.full_name, wp.name
            ),
            None => format!(" ({})", self.ctrl.config.full_name),
        };
        let max_rest = (inner_w - pm.w - um.w).max(20.0);
        let rest_trunc = truncate_to_width(&rest, &sub_st, max_rest);
        let rm = Node::measure_text(&rest_trunc, &sub_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x + pm.w + um.w, y, rm.w, rm.h),
            content: rest_trunc,
            style: sub_st,
        });

        y += pm.h + space::MD;

        // TPM 2.0 status banner (honest warning_fg notice on Tier N).
        let tier = self.ctrl.config.tpm_tier;
        let (banner_icon, banner_fg) = if tier.is_tpm_backed() {
            (phosphor::SHIELD_CHECK, t.success_fg())
        } else {
            (phosphor::WARNING, t.warning_fg())
        };
        let banner_h = 44.0;
        let banner_r = Rect::new(inner_x, y, inner_w, banner_h);
        ctx.add(Node::Rect {
            rect: banner_r,
            fill: tint_over(banner_fg, 0.25, t.border_default()),
            radius: radius::SM,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                banner_r.x() + stroke::DEFAULT,
                banner_r.y() + stroke::DEFAULT,
                banner_r.w() - 2.0 * stroke::DEFAULT,
                banner_r.h() - 2.0 * stroke::DEFAULT,
            ),
            fill: tint_over(banner_fg, 0.08, t.bg_canvas()),
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });
        let b_ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 16.0,
            weight: Weight::Regular,
            color: banner_fg,
        };
        let b_ic_s = banner_icon.to_string();
        let bim = Node::measure_text(&b_ic_s, &b_ic_st);
        ctx.add(Node::Text {
            rect: Rect::new(
                inner_x + space::SM,
                y + (banner_h - bim.h) * 0.5,
                bim.w,
                bim.h,
            ),
            content: b_ic_s,
            style: b_ic_st,
        });
        let b_txt_x = inner_x + space::SM + bim.w + space::XS;
        let b_txt_w = (inner_x + inner_w - space::SM - b_txt_x).max(40.0);
        let b_txt_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: banner_fg,
        };
        let b_txt = truncate_to_width(tier.summary(), &b_txt_st, b_txt_w);
        let btm = Node::measure_text(&b_txt, &b_txt_st);
        ctx.add(Node::Text {
            rect: Rect::new(b_txt_x, y + (banner_h - btm.h) * 0.5, btm.w, btm.h),
            content: b_txt,
            style: b_txt_st,
        });

        y += banner_h + space::LG;

        // Passcode field (secret).
        let lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: t.text_primary(),
        };
        let l1 = "Passcode";
        let l1m = Node::measure_text(l1, &lbl_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, l1m.w, l1m.h),
            content: l1.into(),
            style: lbl_st.clone(),
        });
        y += l1m.h + space::XXS;

        TextField::new(self.ctrl.passcode.clone())
            .key(1)
            .autofocus(true)
            .placeholder("At least 8 characters")
            .at(inner_x, y)
            .width(inner_w)
            .render(ctx);
        y += 32.0 + space::MD;

        // Confirm passcode field (secret).
        let l2 = "Confirm Passcode";
        let l2m = Node::measure_text(l2, &lbl_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, l2m.w, l2m.h),
            content: l2.into(),
            style: lbl_st,
        });
        y += l2m.h + space::XXS;

        let ctrl_submit = self.ctrl.clone();
        TextField::new(self.ctrl.confirm_passcode.clone())
            .key(2)
            .placeholder("Re-enter passcode")
            .at(inner_x, y)
            .width(inner_w)
            .on_submit(move |_| ctrl_submit.advance_to_recovery())
            .render(ctx);
        y += 32.0 + space::SM;

        // Live strength / validation feedback.
        let validation = self.ctrl.passcode_validation();
        let err = self.ctrl.error_message.get_cloned();
        let (fb_text, fb_color) = if !err.is_empty() {
            (err, t.danger_fg())
        } else {
            let color = match validation.strength {
                PasscodeStrength::Empty => t.text_tertiary(),
                PasscodeStrength::TooShort | PasscodeStrength::Weak => t.danger_fg(),
                PasscodeStrength::Fair => t.warning_fg(),
                PasscodeStrength::Good | PasscodeStrength::Strong => {
                    if validation.is_valid {
                        t.success_fg()
                    } else if !self.ctrl.confirm_passcode.get_cloned().text().is_empty() {
                        t.danger_fg()
                    } else {
                        t.text_secondary()
                    }
                }
            };
            (validation.feedback.clone(), color)
        };
        let fb_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Medium,
            color: fb_color,
        };
        let fb_trunc = truncate_to_width(&fb_text, &fb_st, inner_w);
        let fbm = Node::measure_text(&fb_trunc, &fb_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, fbm.w, fbm.h),
            content: fb_trunc,
            style: fb_st,
        });

        // Divider + Action footer (single primary CTA).
        let div_y = layout.step_a_continue.y() - space::MD;
        ctx.add(Node::Rect {
            rect: Rect::new(inner_x, div_y, inner_w, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        let ctrl_next = self.ctrl.clone();
        Button::primary("Continue to Recovery Key")
            .at(layout.step_a_continue.x(), layout.step_a_continue.y())
            .width(layout.step_a_continue.w())
            .height(layout.step_a_continue.h())
            .enabled(validation.is_valid)
            .on_click(move || ctrl_next.advance_to_recovery())
            .render(ctx);
    }

    fn render_step_recovery(&self, ctx: &mut Ctx, t: Semantic, layout: FirstBootLayout) {
        let pad = space::LG;
        let inner_x = layout.card.x() + pad;
        let inner_w = layout.card.w() - 2.0 * pad;
        let mut y = layout.card.y() + pad;

        // Card header + TPM badge.
        let heading_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::MD,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let heading = "Save Your Recovery Key";
        let hm = Node::measure_text(heading, &heading_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, hm.w, hm.h),
            content: heading.into(),
            style: heading_st,
        });
        self.render_tpm_badge(ctx, t, inner_x + inner_w, y - 2.0);

        y += hm.h + space::XS;

        let sub_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let sub = "Store this key offline — it is the only way to recover encrypted personas.";
        let sub_trunc = truncate_to_width(sub, &sub_st, inner_w);
        let sm = Node::measure_text(&sub_trunc, &sub_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, y, sm.w, sm.h),
            content: sub_trunc,
            style: sub_st,
        });

        // RecoveryKeyCard with Reveal/Hide, SEAL_CHECK badge, Copy/Save/Print hooks,
        // and mandatory confirmation gate.
        let ctrl_copy = self.ctrl.clone();
        let ctrl_save = self.ctrl.clone();
        let ctrl_print = self.ctrl.clone();
        let card = RecoveryKeyCard::new(
            self.ctrl.card_state.clone(),
            layout.recovery_card,
            self.ctrl.recovery_code.as_str(),
        )
        .title("Account Recovery Key")
        .checksum_valid(self.ctrl.checksum_valid)
        .confirm_mode(self.ctrl.confirm_mode)
        .confirm_label("I have saved my recovery key in a safe place")
        .on_copy(move || ctrl_copy.trigger_copy())
        .on_save_usb(move || ctrl_save.trigger_save())
        .on_print(move || ctrl_print.trigger_print());

        let confirmed = card.is_confirmed();
        let card_h = card.height_px();
        card.render(ctx);

        // Action feedback or error line below RecoveryKeyCard.
        let status_y = layout.recovery_card.y() + card_h + space::SM;
        let err = self.ctrl.error_message.get_cloned();
        let fb = self.ctrl.action_feedback.get_cloned();
        let (msg, color) = if !err.is_empty() {
            (err, t.danger_fg())
        } else if !fb.is_empty() {
            (fb, t.success_fg())
        } else if !confirmed {
            (
                "Check the confirmation box above to enable Finish & Seal Vault.".to_string(),
                t.text_tertiary(),
            )
        } else {
            (
                "Ready to seal your encrypted vault and hand off to login.".to_string(),
                t.success_fg(),
            )
        };
        let msg_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Medium,
            color,
        };
        let msg_trunc = truncate_to_width(&msg, &msg_st, inner_w);
        let mm = Node::measure_text(&msg_trunc, &msg_st);
        ctx.add(Node::Text {
            rect: Rect::new(inner_x, status_y, mm.w, mm.h),
            content: msg_trunc,
            style: msg_st,
        });

        // Divider + Footer actions (Back + single Primary CTA gated on confirmation).
        let div_y = layout.step_b_finish.y() - space::MD;
        ctx.add(Node::Rect {
            rect: Rect::new(inner_x, div_y, inner_w, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        let done = self.ctrl.completed.get();
        let ctrl_back = self.ctrl.clone();
        Button::secondary("Back")
            .at(layout.step_b_back.x(), layout.step_b_back.y())
            .width(layout.step_b_back.w())
            .height(layout.step_b_back.h())
            .enabled(!done)
            .on_click(move || ctrl_back.back_to_passcode())
            .render(ctx);

        let ctrl_finish = self.ctrl.clone();
        Button::primary("Finish & Seal Vault")
            .at(layout.step_b_finish.x(), layout.step_b_finish.y())
            .width(layout.step_b_finish.w())
            .height(layout.step_b_finish.h())
            .enabled(confirmed && !done)
            .on_click(move || ctrl_finish.finish_and_seal())
            .render(ctx);
    }
}

impl View for FirstBootOobeView {
    fn render(&self, ctx: &mut Ctx) {
        // Trusted §14.4 / §15 surface: non-themeable fixed trusted Light palette.
        let t = Semantic::LIGHT;
        let win_w = self.ctrl.viewport_w.get();
        let win_h = self.ctrl.viewport_h.get();
        let layout = first_boot_layout(win_w, win_h);

        // Fullscreen Atrium deep-teal trusted window background (consistent with vestibulum).
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, win_w, win_h),
            fill: t.bg_window(),
            radius: 0.0,
        });
        let on_bg = t.text_auto_on(t.bg_window());

        // Outer trusted header directly on bg_window() with auto-contrast text.
        let hdr_y = (layout.card.y() - APP_MARK_SIZE - space::MD).max(space::SM);
        AppMark::new(phosphor::LOCK_KEY, "Atrium Setup").render_at(ctx, layout.card.x(), hdr_y);

        let title_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::MD,
            weight: Weight::Semibold,
            color: on_bg,
        };
        let title = "Atrium Setup";
        let tm = Node::measure_text(title, &title_st);
        ctx.add(Node::Text {
            rect: Rect::new(
                layout.card.x() + APP_MARK_SIZE + space::XS,
                hdr_y + (APP_MARK_SIZE - tm.h) * 0.5,
                tm.w,
                tm.h,
            ),
            content: title.into(),
            style: title_st,
        });

        let step_label = match self.ctrl.step.get() {
            OobeStep::Passcode => "Step 1 of 2 · Passcode & TPM",
            OobeStep::RecoveryKey => "Step 2 of 2 · Recovery Key",
        };
        let step_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: on_bg.with_alpha(0.90),
        };
        let sm = Node::measure_text(step_label, &step_st);
        ctx.add(Node::Text {
            rect: Rect::new(
                layout.card.x() + layout.card.w() - sm.w,
                hdr_y + (APP_MARK_SIZE - sm.h) * 0.5,
                sm.w,
                sm.h,
            ),
            content: step_label.into(),
            style: step_st,
        });

        // Centered elevated stone card (1 px border_default + bg_elevated, radius::MD).
        ctx.add(Node::Rect {
            rect: layout.card,
            fill: t.border_default(),
            radius: radius::MD,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                layout.card.x() + stroke::DEFAULT,
                layout.card.y() + stroke::DEFAULT,
                layout.card.w() - 2.0 * stroke::DEFAULT,
                layout.card.h() - 2.0 * stroke::DEFAULT,
            ),
            fill: t.bg_elevated(),
            radius: (radius::MD - stroke::DEFAULT).max(0.0),
        });

        match self.ctrl.step.get() {
            OobeStep::Passcode => self.render_step_passcode(ctx, t, layout),
            OobeStep::RecoveryKey => self.render_step_recovery(ctx, t, layout),
        }

        // Quiet auto-contrast footer caption directly on bg_window().
        let foot_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: on_bg.with_alpha(0.85),
        };
        let foot = if self.ctrl.config.tpm_tier.is_tpm_backed() {
            "Trusted first-boot setup · Encrypted per-persona vaults sealed to target PCRs"
        } else {
            "Trusted first-boot setup · Encrypted per-persona vaults (passcode + recovery key)"
        };
        let fm = Node::measure_text(foot, &foot_st);
        let foot_y = layout.card.y() + layout.card.h() + space::SM;
        if foot_y + fm.h <= win_h - space::XS {
            ctx.add(Node::Text {
                rect: Rect::new(layout.card.x(), foot_y, fm.w, fm.h),
                content: foot.into(),
                style: foot_st,
            });
        }
    }
}

/// Build a headless Pergola [`App`] for [`FirstBootOobeView`] (used by live runner and tests).
pub fn build_first_boot_app(
    config: OobePendingConfig,
    oobe_file: Option<PathBuf>,
    backend: Arc<dyn OobeEnrollmentBackend>,
    hooks: Arc<dyn RecoveryActionHooks>,
) -> Result<(App<FirstBootOobeView>, FirstBootController), String> {
    let dirty = Arc::new(AtomicBool::new(true));
    let ctrl = FirstBootController::new(config, oobe_file, backend, hooks, Arc::clone(&dirty))?;
    let view = FirstBootOobeView::new(ctrl.clone());
    let mut app = App::new_with_flag(view, dirty);
    // Non-themeable trusted surface (§14.4 & §15).
    app.set_theme(Semantic::LIGHT);
    Ok((app, ctrl))
}

/// Run the live First-Boot Encryption & Recovery Key OOBE on `frescod`.
pub fn run_first_boot_oobe(oobe_file: &Path, demo: bool) -> io::Result<()> {
    let (config, removable_oobe_file) = if demo {
        if oobe_file != Path::new(DEFAULT_OOBE_PENDING_PATH) && oobe_file.exists() {
            let cfg = read_oobe_pending(oobe_file)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            (cfg, Some(oobe_file.to_path_buf()))
        } else {
            (OobePendingConfig::demo(), None)
        }
    } else {
        let cfg = read_oobe_pending(oobe_file)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        (cfg, Some(oobe_file.to_path_buf()))
    };

    let backend: Arc<dyn OobeEnrollmentBackend> = if demo {
        Arc::new(DemoEnrollmentBackend::new())
    } else {
        let b = OstiariusEnrollmentBackend::from_env();
        if b.finish_interrupted(&config.username, oobe_file).map_err(io::Error::other)? {
            return Ok(());
        }
        Arc::new(b)
    };
    let hooks: Arc<dyn RecoveryActionHooks> = Arc::new(DefaultRecoveryHooks::from_env());

    let mut desc = WindowDesc::new("Atrium Setup", SizeSpec::FullScreen);
    desc.hints = WindowHints {
        server_decorations: Some(false),
        role: Some(WmRole::Background),
        ..WindowHints::default()
    };
    let mut win = open_oobe_window(&desc)?;
    let win_id = win.id();

    let (mut app, ctrl) = build_first_boot_app(config, removable_oobe_file, backend, hooks)
        .map_err(io::Error::other)?;
    ctrl.viewport_w.set(win.width);
    ctrl.viewport_h.set(win.height);
    if demo {
        // In --demo showcase/screenshot mode, open directly on Step B showing the
        // revealed 6x5 Crockford RecoveryKeyCard with Back still able to inspect Step A.
        ctrl.passcode
            .set(TextEdit::new("Atrium-Demo-2026!").secret(true));
        ctrl.confirm_passcode
            .set(TextEdit::new("Atrium-Demo-2026!").secret(true));
        ctrl.card_state.set_revealed(true);
        ctrl.step.set(OobeStep::RecoveryKey);
    }

    win.paint(&mut app)?;

    while !ctrl.completed.get() {
        let mut demo_exit = false;
        match win.step_with(&mut app, Some(Duration::from_millis(100)), |ev| match ev {
            fresco_client::Event::Key {
                window_id,
                hid_usage: 0x29,
                pressed: true,
                ..
            } if *window_id == win_id && demo => {
                demo_exit = true;
                true
            }
            // §14.4 & §15: trusted surface is non-themeable; consume Appearance events.
            fresco_client::Event::Appearance(_) => true,
            _ => false,
        })? {
            StepResult::Closed if demo => break,
            // Production first-boot OOBE is a trusted setup surface; do not dismiss on Close.
            StepResult::Closed => {}
            StepResult::Event(_) | StepResult::Timeout => {}
        }

        if demo_exit {
            break;
        }
        if (ctrl.viewport_w.get() - win.width).abs() > 0.5
            || (ctrl.viewport_h.get() - win.height).abs() > 0.5
        {
            ctrl.viewport_w.set(win.width);
            ctrl.viewport_h.set(win.height);
        }
    }

    Ok(())
}

/// Hard upper bound on recovery code file size in bytes (`128 B`).
pub const MAX_RECOVERY_FILE_BYTES: usize = MAX_CODE_INPUT_BYTES;

/// RAII wrapper that scrubs a byte vector with [`zeroize_bytes`] on drop.
struct SecretBytes(Vec<u8>);

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// RAII wrapper that scrubs a UTF-8 string with [`zeroize_bytes`] on drop.
pub(crate) struct SecretString(pub(crate) String);

impl SecretString {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // SAFETY: Overwriting a `String`'s backing buffer with ASCII NUL (`0x00`)
        // preserves the valid UTF-8 invariant, and `self` is dropped immediately.
        let bytes = unsafe { self.0.as_bytes_mut() };
        zeroize_bytes(bytes);
    }
}

/// Strictly read a secret file (passcode or recovery code) without following symlinks.
///
/// Enforces:
/// - `O_RDONLY | O_NOFOLLOW | O_NONBLOCK` (refuses symlinks and never blocks on FIFOs)
/// - `fstat` regular file (`S_IFREG`)
/// - When `require_private_mode` is true, refuses any file with `mode & 0o077 != 0`
///   (must be `0600` or stricter)
/// - Bounded read `<= max_bytes` (rejects oversized files)
/// - Valid UTF-8 with at most one trailing `\n` or `\r\n` trimmed
pub fn read_secret_file(
    path: &Path,
    max_bytes: usize,
    require_private_mode: bool,
) -> Result<String, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open secret file {}: {e}", path.display()))?;

    let meta = f
        .metadata()
        .map_err(|e| format!("fstat secret file {}: {e}", path.display()))?;

    let mode = meta.mode();
    if (mode & u32::from(libc::S_IFMT)) != u32::from(libc::S_IFREG) {
        return Err(format!(
            "secret file {} is not a regular file",
            path.display()
        ));
    }

    if require_private_mode && (mode & 0o077) != 0 {
        return Err(format!(
            "secret file {} has overly permissive mode {:04o} (must be 0600 or stricter)",
            path.display(),
            mode & 0o777
        ));
    }

    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "secret file {} exceeds {max_bytes} bytes",
            path.display()
        ));
    }

    let cap = usize::try_from(meta.len()).unwrap_or(max_bytes).min(max_bytes);
    let mut raw = SecretBytes(Vec::with_capacity(cap));
    let limit = (max_bytes as u64).saturating_add(1);
    f.take(limit)
        .read_to_end(&mut raw.0)
        .map_err(|e| format!("read secret file {}: {e}", path.display()))?;

    if raw.0.len() > max_bytes {
        return Err(format!(
            "secret file {} exceeds {max_bytes} bytes",
            path.display()
        ));
    }

    if std::str::from_utf8(&raw.0).is_err() {
        return Err(format!(
            "secret file {} is not valid UTF-8",
            path.display()
        ));
    }

    // Trim at most one trailing `\n` or `\r\n`.
    if raw.0.last() == Some(&b'\n') {
        raw.0.pop();
        if raw.0.last() == Some(&b'\r') {
            raw.0.pop();
        }
    }

    String::from_utf8(std::mem::take(&mut raw.0)).map_err(|e| {
        let mut bytes = e.into_bytes();
        zeroize_bytes(&mut bytes);
        format!("secret file {} is not valid UTF-8", path.display())
    })
}

/// Atomically create a `0600` recovery output file (`O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW`)
/// containing `<code>\n` and sync it to disk.
fn write_recovery_file_exclusive(path: &Path, code: &str) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("create recovery file {}: {e}", path.display()))?;

    if let Err(e) = f.set_permissions(std::fs::Permissions::from_mode(0o600)) {
        drop(f);
        let _ = std::fs::remove_file(path);
        return Err(format!("chmod 0600 recovery file {}: {e}", path.display()));
    }

    let payload = SecretString(format!("{code}\n"));
    let write_res = f
        .write_all(payload.as_str().as_bytes())
        .and_then(|()| f.sync_all());
    drop(payload);

    if let Err(e) = write_res {
        drop(f);
        let _ = std::fs::remove_file(path);
        return Err(format!("write recovery file {}: {e}", path.display()));
    }
    Ok(())
}

/// Mode 4: Headless first-boot vault sealing CLI (`--first-boot-cli`).
///
/// Reads `oobe-pending.toml`, reads and validates a `0600`-private passcode file,
/// generates a fresh 6×5 Crockford recovery code, seals the vault via `backend`,
/// persists (mode `0600`, `O_CREAT | O_EXCL | O_NOFOLLOW`) or prints the recovery
/// code, and removes `oobe-pending.toml`. All secret buffers are scrubbed via
/// [`zeroize_bytes`] on every exit path.
pub fn run_first_boot_cli(
    oobe_file: &Path,
    passcode_file: &Path,
    recovery_out: Option<&Path>,
    backend: &dyn OobeEnrollmentBackend,
) -> Result<(), String> {
    run_first_boot_cli_with(oobe_file, passcode_file, recovery_out, None, backend)
}

/// As [`run_first_boot_cli`]; with `recovery_in` (a restore from a backup
/// disk, backup.md §15.7 step 5) the account is sealed with that existing
/// recovery key, which arcad's held restore requires, and no new key is
/// made or shown.
pub fn run_first_boot_cli_with(
    oobe_file: &Path,
    passcode_file: &Path,
    recovery_out: Option<&Path>,
    recovery_in: Option<&Path>,
    backend: &dyn OobeEnrollmentBackend,
) -> Result<(), String> {
    if recovery_in.is_some() && recovery_out.is_some() {
        return Err("--recovery-out does not go with an existing recovery key".into());
    }
    let cfg = read_oobe_pending(oobe_file)
        .map_err(|e| format!("read oobe-pending {}: {e}", oobe_file.display()))?;

    let pass = SecretString(read_secret_file(passcode_file, MAX_PASSCODE_LEN, true)?);
    let validation = validate_passcode(pass.as_str(), pass.as_str());
    if !validation.is_valid {
        return Err(format!("invalid passcode: {}", validation.feedback));
    }

    // Fail closed before sealing if `--recovery-out` already exists or is a symlink.
    if let Some(out_path) = recovery_out {
        match std::fs::symlink_metadata(out_path) {
            Ok(_) => {
                return Err(format!(
                    "refusing to overwrite existing recovery output path {}",
                    out_path.display()
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot inspect recovery output path {}: {e}",
                    out_path.display()
                ));
            }
        }
    }

    if let Some(rin) = recovery_in {
        let code = SecretString(read_secret_file(rin, MAX_RECOVERY_FILE_BYTES, true)?);
        let code = code.as_str().trim();
        let _check = decode_recovery_code(code).map_err(|e| format!("invalid recovery code: {e}"))?;
        drop(_check);
        backend.seal_vault(&cfg.username, pass.as_str(), code)?;
        drop(pass);
        remove_oobe_pending(oobe_file)
            .map_err(|e| format!("vault sealed, but failed to remove {}: {e}", oobe_file.display()))?;
        println!("RESTORE_SEALED user={}", cfg.username);
        return Ok(());
    }

    let secret = RecoverySecret::generate()
        .map_err(|e| format!("failed to generate recovery key: {e}"))?;
    let code = secret.encode_code();
    drop(secret);

    let _check = decode_recovery_code(code.as_str())
        .map_err(|e| format!("generated recovery code failed self-check: {e}"))?;
    drop(_check);

    backend.seal_vault(&cfg.username, pass.as_str(), code.as_str())?;
    // Scrub passcode immediately once sealing completes.
    drop(pass);

    if let Some(out_path) = recovery_out {
        write_recovery_file_exclusive(out_path, code.as_str())?;
    } else {
        println!("RECOVERY_CODE={}", code.as_str());
    }
    drop(code);

    remove_oobe_pending(oobe_file).map_err(|e| {
        format!(
            "vault sealed, but failed to remove {}: {e}",
            oobe_file.display()
        )
    })?;

    Ok(())
}

/// Mode 5: Headless vault recovery CLI (`--recover-cli`).
///
/// Validates `user`, reads and checksum-verifies the 6×5 Crockford recovery code,
/// reads and validates the `0600`-private new passcode file, invokes
/// `backend.recover_vault`, scrubs all secret buffers on every exit path, and
/// prints `RECOVER_OK user=<user>`.
pub fn run_recover_cli(
    user: &str,
    recovery_file: &Path,
    new_passcode_file: &Path,
    backend: &dyn OobeEnrollmentBackend,
) -> Result<(), String> {
    if !is_valid_username(user) {
        return Err(format!("invalid username {user:?}"));
    }

    let code = SecretString(read_secret_file(
        recovery_file,
        MAX_RECOVERY_FILE_BYTES,
        false,
    )?);
    let _decoded = decode_recovery_code(code.as_str())
        .map_err(|e| format!("invalid recovery code: {e}"))?;
    drop(_decoded);

    let new_pass = SecretString(read_secret_file(
        new_passcode_file,
        MAX_PASSCODE_LEN,
        true,
    )?);
    let validation = validate_passcode(new_pass.as_str(), new_pass.as_str());
    if !validation.is_valid {
        return Err(format!("invalid new passcode: {}", validation.feedback));
    }

    backend.recover_vault(user, code.as_str(), new_pass.as_str())?;
    drop(new_pass);
    drop(code);

    println!("RECOVER_OK user={user}");
    Ok(())
}
