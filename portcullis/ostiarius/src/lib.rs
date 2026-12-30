//! Ostiarius — the doorkeeper. The privileged session-manager (the display-manager
//! role): a trusted system service, NOT an Insula app, brought up by the boot
//! service manager outside the manifest gate.
//!
//! It answers "who launches the session, if vestibulum and Forum can't?" (they are
//! Insula apps — no jail_set/setuid/exec). Ostiarius doesn't exec either: it
//! **requests** launches from Portcullis → **jaild** (the sole launcher), via the
//! same verify → allocate-uid → register → CreateJail path as `atrium-launch`.
//! What it owns is the orchestration:
//!
//!   boot()        → request jaild to launch vestibulum (the login UI), full-screen
//!   authenticate  → (pam; stubbed here) credential → human uid
//!   login(human)  → bind the seat (`portcullis_peer::seat`) + launch the session
//!                   layer (forum-wm + forum-bar + forum-dock + forum-shelf + prelum-status for GUI;
//!                   a zsh console-shell for CLI)
//!   logout()      → tear the session down + unbind the seat → back to vestibulum
//!
//! The launch is behind a [`Launcher`] seam: the real [`JaildLauncher`] drives the
//! TCB; tests use a recording mock. Invariants: only Forum carries
//! `window-management`; every session app runs as the human; ostiarius only ever
//! *requests* (no exec path here).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::HashMap;
use std::path::PathBuf;

pub use portcullis_peer::seat;

/// Which vestibulum frontend authenticated — GUI (on Fresco) or CLI (a tty/serial
/// console, the display-down fallback). Same trusted flow either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frontend {
    Gui,
    Cli,
}

/// A launch ostiarius asks the TCB to perform. jaild verifies, allocates a
/// dedicated uid under `owner` (the human), registers it, jails + execs `bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub app_id: String,
    pub owner: String,
    pub manifest: PathBuf,
    pub sig: PathBuf,
    pub jail_path: String,
    pub bin: String,
    pub argv: Vec<String>,
    /// Whom it is shown to: the lock screen's locked person. How the program
    /// is told is in its session manifest (`person_option`).
    pub for_person: Option<String>,
    /// Manifest caps (for context/audit; portcullisd verifies/grants them).
    pub caps: Vec<&'static str>,
}

/// The jail of one launch. A person's have names of their own: of two people
/// signed in, each has a dock (docs/spec/ostiarius-privsep.md §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jail {
    pub name: String,
    /// Its process, which says which launch it is. Not the jail's number: jaild
    /// answers 0 for that when it starts a program in a jail.
    pub pid: i32,
}

impl Jail {
    /// The login or lock screen's, whichever launch: the name is the machine's.
    /// No program is process 0, so waiting for the end of this one waits for nothing.
    fn screen() -> Jail {
        Jail { name: jail_name(VESTIBULUM), pid: 0 }
    }
}

/// The launcher seam — the only thing that reaches the TCB. Production:
/// [`JaildLauncher`] (verify → allocate → register → jaild). Tests: a recorder.
pub trait Launcher {
    /// Request a jailed launch; returns the jail it got.
    fn launch(&mut self, spec: &LaunchSpec) -> Result<Jail, String>;
    /// Tear down the jail called `jail` (best-effort).
    fn teardown(&mut self, jail: &str) -> Result<(), String>;
    /// `user` is logging out: their apps and workspaces stop and their app
    /// overlays are unmounted before their Arca locks (tessera-encryption.md
    /// E6). The default (demo launchers) has nothing to stop.
    fn session_ended(&mut self, _user: &str) -> Result<(), String> {
        Ok(())
    }
    /// Quiesce one named persona of `user` (close its apps and unmount its
    /// overlays) before locking its Arca/Tessera keys across sleep.
    fn persona_ended(&mut self, _user: &str, _persona: &str) -> Result<(), String> {
        Ok(())
    }
    /// `user`'s session components are up: start the background apps they
    /// allowed to open at sign-in (background-apps.md §3.3). The default
    /// (demo launchers) has none.
    fn start_background(&mut self, _user: &str) -> Result<(), String> {
        Ok(())
    }
    /// Verify a credential, returning the canonical username. The default is the
    /// dev stub (any non-empty credential); the production [`JaildLauncher`]
    /// forwards it to the portcullisd broker, which runs PAM as root — the jailed
    /// ostiarius never reads shadow. See docs/spec/ostiarius-privsep.md §2.2.
    fn verify_credential(&self, user: &str, password: &str) -> Result<String, String> {
        if user.is_empty() || password.is_empty() {
            Err("authentication failed".into())
        } else {
            Ok(user.to_string())
        }
    }
}

const APPS_DIR: &str = "/usr/local/share/atrium/apps";
/// Per-jail root directory for session apps (closes the §9.1 isolation gap — a
/// real root instead of the old `path="/"`). The `JaildLauncher` populates it
/// (nullfs lib/bundle/socket mounts) and jaild mounts a per-jail devfs. The
/// policy allows `/var/lib/atrium/jails/*` (rw_pattern).
const JAILS_DIR: &str = "/var/lib/atrium/jails";

fn spec(app_id: &str, owner: &str, bin: &str, argv: &[&str], caps: Vec<&'static str>) -> LaunchSpec {
    let dir = format!("{APPS_DIR}/{app_id}");
    LaunchSpec {
        app_id: app_id.to_string(),
        owner: owner.to_string(),
        manifest: format!("{dir}/atrium.toml").into(),
        sig: format!("{dir}/atrium.toml.sig").into(),
        // A REAL per-jail root (not "/"), so the app sees only its rootfs + the
        // ruleset-restricted /dev — the §9.1 isolation fix. The JaildLauncher
        // builds the standard nullfs mounts (libs + the apps/<id> bundle + the
        // service sockets) into it and asks jaild for the per-jail devfs. The
        // non-jaild demo launchers ignore the path (they only log).
        jail_path: format!("{JAILS_DIR}/{app_id}"),
        // A leading-"/" bin is an absolute system path (the CLI console shell);
        // otherwise it's the component's bundle binary, apps/<id>/bin/<name> —
        // which is what jaild's exec allow-list permits (the apps/ prefix).
        bin: if bin.starts_with('/') { bin.to_string() } else { format!("{dir}/bin/{bin}") },
        argv: argv.iter().map(|s| s.to_string()).collect(),
        for_person: None,
        caps,
    }
}

/// The session layer to launch for a frontend, owned by `human`.
fn session_layer(human: &str, frontend: Frontend) -> Vec<LaunchSpec> {
    match frontend {
        // The Forum desktop, each component its own jailed app (forum.md §3): the
        // WM core (sole window-management) + the chrome (graphics + forum-control,
        // never window-management). App-ids/caps match each component's
        // atrium.toml. The overview is launched on-demand, not at session start.
        // Audio policy (choragusd) is a system service for the seat, not a
        // per-human component (lyra-v1.md §3, decision 3): it gates each
        // stream on the active session itself.
        Frontend::Gui => vec![
            spec("org.atrium.forum-wm", human, "forum-wm", &[], vec!["graphics", "window-management", "notify", "media-control", "audio-control"]),
            spec("org.atrium.forum-bar", human, "forum-bar", &[], vec!["graphics", "forum-control", "audio-control", "media-control", "removable-media", "session-lock"]),
            spec("org.atrium.forum-dock", human, "forum-dock", &[], vec!["graphics", "forum-control"]),
            // Notifications and alarms (tabula.md §5): this person's alone.
            spec("org.atrium.forum-shelf", human, "forum-shelf", &[], vec!["graphics", "notify", "app-launch", "notification-shelf", "audio"]),
            // Printing's status item and notices (printing.md §6.6): no
            // window, no graphics; prelumd knows it by this app id.
            spec("org.atrium.prelum-status", human, "prelum-status", &[], vec!["status-item", "notify"]),
        ],
        // Display-down fallback: a login zsh in the human's session jail (the
        // decided shell; the jail is the boundary, not a custom shell). No Forum.
        Frontend::Cli => vec![
            spec("org.atrium.console-shell", human, "/usr/local/bin/zsh", &["-l"], vec!["console"]),
        ],
    }
}

/// Seam over `arcad::client::VestibulumLink` so tests can verify Arca
/// lock/unlock ordering without requiring an external socket daemon.
pub trait SecretVault {
    /// Whether `passcode` is `user`'s; `None` for a person without a store.
    fn verify(&self, user: &str, passcode: &[u8]) -> Result<Option<bool>, arcad::client::ClientError>;
    fn unlock(&self, user: &str, passcode: &[u8]) -> Result<arcad::client::Unlocked, arcad::client::ClientError>;
    fn create_with_recovery(
        &self,
        user: &str,
        passcode: &[u8],
        recovery_key: &[u8; 32],
    ) -> Result<(), arcad::client::ClientError>;
    fn recover(
        &self,
        user: &str,
        recovery_key: &[u8; 32],
        new_passcode: &[u8],
    ) -> Result<(), arcad::client::ClientError>;
    fn lock(&self, user: &str) -> Result<(), arcad::client::ClientError>;
    fn lock_persona(&self, user: &str, persona: &str) -> Result<(), arcad::client::ClientError>;
    fn unlock_persona(&self, user: &str, persona: &str) -> Result<(), arcad::client::ClientError>;
}

impl SecretVault for arcad::client::VestibulumLink {
    fn verify(&self, user: &str, passcode: &[u8]) -> Result<Option<bool>, arcad::client::ClientError> {
        self.verify(user, passcode)
    }
    fn unlock(&self, user: &str, passcode: &[u8]) -> Result<arcad::client::Unlocked, arcad::client::ClientError> {
        self.unlock(user, passcode)
    }
    fn create_with_recovery(
        &self,
        user: &str,
        passcode: &[u8],
        recovery_key: &[u8; 32],
    ) -> Result<(), arcad::client::ClientError> {
        self.create_with_recovery(user, passcode, recovery_key)
    }
    fn recover(
        &self,
        user: &str,
        recovery_key: &[u8; 32],
        new_passcode: &[u8],
    ) -> Result<(), arcad::client::ClientError> {
        self.recover(user, recovery_key, new_passcode)
    }
    fn lock(&self, user: &str) -> Result<(), arcad::client::ClientError> {
        self.lock(user)
    }
    fn lock_persona(&self, user: &str, persona: &str) -> Result<(), arcad::client::ClientError> {
        self.lock_persona(user, persona)
    }
    fn unlock_persona(&self, user: &str, persona: &str) -> Result<(), arcad::client::ClientError> {
        self.unlock_persona(user, persona)
    }
}

/// Who `user` is, if `password` is theirs. A person with an Arca store has one
/// passcode, the store's: no hash of it is kept anywhere, and on a machine with
/// a TPM guesses run into the TPM's lockout. The system password (PAM, through
/// the broker) counts only for a person without a store: an account that was
/// made by hand. When no arcad listens at all the broker is asked as well, so
/// that a development machine without Arca keeps its logins: it looks on disk
/// and refuses anyone who has a store. Neither opens an installed system: the
/// account made there has no system password (`pw useradd -w no`).
pub fn check_passcode(
    vault: Option<&dyn SecretVault>,
    user: &str,
    password: &str,
    system: impl FnOnce(&str, &str) -> Result<String, String>,
) -> Result<String, String> {
    if user.is_empty() || password.is_empty() {
        return Err("authentication failed".into());
    }
    match vault.map(|v| v.verify(user, password.as_bytes())) {
        Some(Ok(Some(true))) => Ok(user.to_string()),
        Some(Ok(Some(false))) => Err("authentication failed".into()),
        Some(Err(arcad::client::ClientError::TooManyGuesses(left))) => {
            let mins = left.as_secs().div_ceil(60).max(1);
            Err(format!("too many wrong passcodes: try again in {mins} minute{}", if mins == 1 { "" } else { "s" }))
        }
        Some(Err(arcad::client::ClientError::Refused(arcad::proto::status::TPM_LOCKOUT))) => {
            Err("too many wrong passcodes: this machine's TPM refuses more for a while".into())
        }
        Some(Err(arcad::client::ClientError::Io(e)))
            if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) =>
        {
            eprintln!("ostiarius: arcad can't be reached ({e}): asking PAM about {user}");
            system(user, password)
        }
        Some(Err(e)) => Err(format!("could not check the passcode with Arca: {e:?}")),
        Some(Ok(None)) | None => system(user, password),
    }
}

/// Maximum named personas allowed per user for sleep-locking (`portcullis_policy::MAX_PERSONAS`).
pub const MAX_LOCK_PERSONAS: usize = 8;

/// The login screen, and the lock screen.
const VESTIBULUM: &str = "org.atrium.vestibulum";

/// A launch to be watched: the login or lock screen, or a part of a desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launched {
    pub app_id: String,
    /// The jail to wait for; one that is gone if the launch failed.
    pub jail: Jail,
    /// Which launch: every one counts up, whatever it launched.
    pub nth: u64,
    /// How long to wait before it is launched again when it ends: longer
    /// each time it ended early, so that one that can't start isn't started
    /// again and again without a pause.
    pub pause: std::time::Duration,
}

/// Called with each launch that is to be repeated if it ends, one that failed
/// included. It has [`Ostiarius::ended`] called once that one has ended and
/// its pause is over ([`control::watch`]).
pub type Watch = Box<dyn Fn(Launched)>;

/// One that lasted this long did start.
const SETTLED: std::time::Duration = std::time::Duration::from_secs(60);

/// The last launch of the login or lock screen, or of a part of a desktop.
#[derive(Debug, Clone, Copy)]
struct Run {
    nth: u64,
    since: std::time::Instant,
    /// How many in a row ended early.
    early: u32,
}

impl Run {
    /// How many in a row ended early, now that this one has ended.
    fn early_now(&self) -> u32 {
        if self.since.elapsed() < SETTLED { self.early.saturating_add(1) } else { 0 }
    }

    /// The pause after it: 1 s, doubling up to 32 s.
    fn pause(&self) -> std::time::Duration {
        std::time::Duration::from_secs(1 << self.early.min(5))
    }
}

/// The part that only the person in front has running.
const WINDOW_MANAGER: &str = "org.atrium.forum-wm";

/// A part of somebody's session: the window manager, the bar, the dock.
struct Part {
    spec: LaunchSpec,
    run: Run,
    /// Its jail; the last one it had, once that has ended.
    jail: Jail,
    /// It ended while somebody else was in front, and is launched again when
    /// its person is back.
    down: bool,
}

/// The doorkeeper.
pub struct Ostiarius<L: Launcher> {
    launcher: L,
    /// Path to the seat's active-session file (default `seat::ACTIVE_SESSION`).
    seat_path: String,
    /// All live sessions: human → the parts launched for them. Fast-user-
    /// switching keeps every session here ALIVE; the seat selects which one is
    /// active (only the active session's audio/windows are live — the seat-aware
    /// Choragus/Forum gate on it).
    sessions: HashMap<String, Vec<Part>>,
    /// Arca, the secret store (docs/spec/arca.md): unlocked with the root key
    /// derived from the passcode at login, locked at sign-out. `None` = not
    /// configured (tests, CLI fallback).
    arca: Option<Box<dyn SecretVault>>,
    /// Per-user named personas configured to close & lock before sleep (D2).
    lock_personas_on_sleep: HashMap<String, Vec<String>>,
    /// Named personas locked during sleep and due to unlock on re-auth.
    sleep_locked_personas: HashMap<String, Vec<String>>,
    /// Sigillum (docs/spec/sigillum.md §12): the lock screen's security-key
    /// unlock and adding a key. `None` = not configured.
    sigillum: Option<Box<dyn sigillum::KeyCheck>>,
    /// Path to the measured-boot-compliant rc-stage GPU trial latch
    /// (`docs/spec/conditor.md` §4.3; default `gpu_trial::DEFAULT_STATE_PATH`).
    gpu_trial_path: PathBuf,
    /// Privileged power/sleep/backlight/sysctl actuator (`docs/spec/power-and-sleep.md`).
    power: Box<dyn power::PowerActuator>,
    watch: Option<Watch>,
    /// How many launches there were ([`Launched::nth`]).
    launches: u64,
    /// The login or lock screen that was opened last.
    screen: Option<Run>,
}

impl<L: Launcher> Ostiarius<L> {
    pub fn new(launcher: L) -> Self {
        Ostiarius {
            launcher,
            seat_path: seat::ACTIVE_SESSION.to_string(),
            sessions: HashMap::new(),
            arca: None,
            lock_personas_on_sleep: HashMap::new(),
            sleep_locked_personas: HashMap::new(),
            sigillum: None,
            gpu_trial_path: PathBuf::from(gpu_trial::DEFAULT_STATE_PATH),
            power: Box::new(power::SystemPowerActuator::from_env()),
            watch: None,
            launches: 0,
            screen: None,
        }
    }

    /// Launch the login or lock screen, and the parts of a desktop, again
    /// when they end while they are needed.
    pub fn with_watch(mut self, watch: Watch) -> Self {
        self.watch = Some(watch);
        self
    }

    /// Inject a custom power actuator (tests).
    pub fn with_power_actuator(mut self, power: Box<dyn power::PowerActuator>) -> Self {
        self.power = power;
        self
    }

    /// Use a non-default GPU trial latch file path (tests).
    pub fn with_gpu_trial_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.gpu_trial_path = path.into();
        self
    }

    /// Access the durable GPU trial latch configured for this instance.
    pub fn gpu_trial_latch(&self) -> gpu_trial::GpuTrialLatch {
        gpu_trial::GpuTrialLatch::new(&self.gpu_trial_path)
    }

    /// Confirm an active `Pending` GPU trial (`Pending -> Confirmed`), called
    /// from the 15 s trusted first-boot confirmation sheet.
    pub fn confirm_gpu_trial(&self) -> Result<gpu_trial::GpuTrialState, gpu_trial::GpuTrialError> {
        self.gpu_trial_latch().confirm_trial()
    }

    /// Revert an active GPU trial (`-> Reverted`), called from the 15 s trusted
    /// first-boot sheet or on confirmation countdown timeout.
    pub fn revert_gpu_trial(&self, reason: &str) -> Result<gpu_trial::GpuTrialState, gpu_trial::GpuTrialError> {
        self.gpu_trial_latch().revert_trial(reason)
    }

    /// Unlock the lock screen through Sigillum's sheet (an enrolled security
    /// key, or the passcode there), and let the user add keys.
    pub fn with_sigillum(mut self, check: Box<dyn sigillum::KeyCheck>) -> Self {
        self.sigillum = Some(check);
        self
    }

    /// The lock screen, unlocked through Sigillum: sigillumd shows its sheet
    /// for the active user and answers verified or not.
    pub fn unlock_with_sigillum(&mut self) -> Result<(), String> {
        let check = self.sigillum.as_ref().ok_or("security keys are not set up")?;
        let active = self.active_human().ok_or("no active session")?;
        if !seat::is_locked_at(&self.seat_path) {
            return Err("the session is not locked".into());
        }
        check.verify(&active)?;
        self.set_locked(false)?;
        self.unlock_sleep_personas(&active);
        Ok(())
    }

    /// Add a security key for the active user, from their unlocked session
    /// (settings). sigillumd asks the passcode before the key registers.
    pub fn enrol_key(&self, name: &str) -> Result<(), String> {
        let check = self.sigillum.as_ref().ok_or("security keys are not set up")?;
        let active = self.active_human().ok_or("no active session")?;
        if seat::is_locked_at(&self.seat_path) {
            return Err("the session is locked".into());
        }
        check.enrol(&active, name)
    }

    /// Unlock and lock the user's Arca store at login and sign-out.
    pub fn with_arca(mut self, socket: impl Into<std::path::PathBuf>) -> Self {
        self.arca = Some(Box::new(arcad::client::VestibulumLink::new(socket)));
        self
    }

    /// Inject a custom Arca secret vault (tests).
    pub fn with_secret_vault(mut self, vault: Box<dyn SecretVault>) -> Self {
        self.arca = Some(vault);
        self
    }

    /// After a successful authentication: derive the user's root key from
    /// the passcode just verified and unlock their secrets. A failure here
    /// is logged and does not stop the login: without Arca the session
    /// simply has no secrets (Arca fails closed, the login does not).
    pub fn unlock_secrets(&self, human: &str, passcode: &str) {
        let Some(arca) = &self.arca else { return };
        match arca.unlock(human, passcode.as_bytes()) {
            Ok(arcad::client::Unlocked::Created) => eprintln!("ostiarius: arca store created for {human}"),
            Ok(arcad::client::Unlocked::Existing) => eprintln!("ostiarius: arca unlocked for {human}"),
            Err(e) => eprintln!("ostiarius: arca unlock for {human} failed: {e:?}"),
        }
    }

    /// First-boot OOBE (`docs/spec/conditor.md` §6.2): generate a fresh 16-byte
    /// CSPRNG secret, format it as a 6x5 Crockford base-32 recovery code with
    /// 22-bit checksum, expand it via HKDF-SHA256 into `recovery[32]`, and call
    /// `arcad`'s `V_CREATE` (`create_with_recovery`). Returns the formatted
    /// `RecoveryCode` (zeroized on drop) for the trusted `RecoveryKeyCard`.
    pub fn create_with_recovery(
        &self,
        human: &str,
        passcode: &str,
    ) -> Result<recovery::RecoveryCode, String> {
        if human.is_empty() || passcode.is_empty() {
            return Err("user and passcode must be non-empty".into());
        }
        let arca = self.arca.as_ref().ok_or("arca is not configured")?;
        let generated = recovery::GeneratedRecovery::generate()
            .map_err(|e| format!("generate recovery key: {e}"))?;
        arca.create_with_recovery(human, passcode.as_bytes(), generated.key.as_bytes())
            .map_err(|e| format!("arca V_CREATE failed: {e:?}"))?;
        Ok(generated.code)
    }

    /// First-boot OOBE (`docs/spec/conditor.md` §6.2): commit a previously
    /// generated 6x5 Crockford recovery code by parsing and verifying its
    /// checksum, deriving `recovery[32]` via HKDF-SHA256, and calling `arcad`'s
    /// `V_CREATE` (`create_with_recovery`).
    pub fn create_with_recovery_code(
        &self,
        human: &str,
        passcode: &str,
        recovery_code: &str,
    ) -> Result<(), String> {
        if human.is_empty() || passcode.is_empty() {
            return Err("user and passcode must be non-empty".into());
        }
        let arca = self.arca.as_ref().ok_or("arca is not configured")?;
        let key = recovery::derive_recovery_key_from_code(recovery_code)
            .map_err(|e| format!("invalid recovery code: {e}"))?;
        arca.create_with_recovery(human, passcode.as_bytes(), key.as_bytes())
            .map_err(|e| format!("arca V_CREATE failed: {e:?}"))
    }

    /// Account recovery (`docs/spec/conditor.md` §6.2): parse a 6x5 Crockford
    /// recovery code, verify its 22-bit SHA-256 checksum, expand `secret_16B`
    /// into `recovery[32]` via HKDF-SHA256, and invoke `arcad`'s `V_RECOVER`
    /// with `new_passcode`.
    pub fn recover_with_code(
        &self,
        human: &str,
        recovery_code: &str,
        new_passcode: &str,
    ) -> Result<(), String> {
        if human.is_empty() || new_passcode.is_empty() {
            return Err("user and new passcode must be non-empty".into());
        }
        let arca = self.arca.as_ref().ok_or("arca is not configured")?;
        let key = recovery::derive_recovery_key_from_code(recovery_code)
            .map_err(|e| format!("invalid recovery code: {e}"))?;
        arca.recover(human, key.as_bytes(), new_passcode.as_bytes())
            .map_err(|e| format!("arca V_RECOVER failed: {e:?}"))
    }

    fn lock_secrets(&self, human: &str) {
        let Some(arca) = &self.arca else { return };
        if let Err(e) = arca.lock(human) {
            eprintln!("ostiarius: arca lock for {human} failed: {e:?}");
        }
    }

    fn unlock_sleep_personas(&mut self, human: &str) {
        let Some(personas) = self.sleep_locked_personas.remove(human) else { return };
        let Some(arca) = &self.arca else { return };
        for persona in personas {
            if let Err(e) = arca.unlock_persona(human, &persona) {
                eprintln!("ostiarius: arca unlock_persona {human}/{persona} after wake failed: {e:?}");
            }
        }
    }

    /// Use a non-default seat file (tests).
    pub fn with_seat_path(mut self, path: impl Into<String>) -> Self {
        self.seat_path = path.into();
        self
    }

    /// Boot: request jaild to launch the login UI (vestibulum). No session yet.
    pub fn boot(&mut self) -> Result<Jail, String> {
        // One from before this process was started again: its jail ended with
        // the sign-in, or still runs, and its mounts are in the way either way.
        self.clear(&Jail::screen().name);
        self.open_screen(None)
    }

    /// One launch, of something that ended early `early` times in a row.
    fn run(&mut self, spec: &LaunchSpec, early: u32) -> (Run, Result<Jail, String>) {
        self.launches += 1;
        let run = Run { nth: self.launches, since: std::time::Instant::now(), early };
        (run, self.launcher.launch(spec))
    }

    fn watch(&self, app_id: &str, jail: Jail, run: Run) {
        if let Some(watch) = &self.watch {
            watch(Launched { app_id: app_id.into(), jail, nth: run.nth, pause: run.pause() });
        }
    }

    /// Launch Vestibulum, whose last jail is gone: the login screen, or the
    /// lock screen over `locked`'s session.
    fn open_screen(&mut self, locked: Option<&str>) -> Result<Jail, String> {
        let mut v = spec(VESTIBULUM, "_login", "vestibulum", &[], vec!["graphics"]);
        v.for_person = locked.map(str::to_string);
        let (run, r) = self.run(&v, self.screen.map_or(0, |s| s.early));
        self.screen = Some(run);
        self.watch(VESTIBULUM, r.clone().unwrap_or_else(|_| Jail::screen()), run);
        r
    }

    /// The `nth` launch has ended, or never started. One that is needed is
    /// launched again; one that was replaced or signed out since is not.
    pub fn ended(&mut self, nth: u64) -> Result<(), String> {
        if self.screen.is_some_and(|s| s.nth == nth) {
            return self.screen_ended();
        }
        let found = self.sessions.iter()
            .find_map(|(human, parts)| Some((human.clone(), parts.iter().position(|p| p.run.nth == nth)?)));
        match found {
            Some((human, i)) => self.part_ended(&human, i),
            None => Ok(()),
        }
    }

    /// The login or lock screen has ended. After a sign-in or an unlock that
    /// is as it should be. While nobody is signed in, or the session is
    /// locked, there must be one: open the next.
    fn screen_ended(&mut self) -> Result<(), String> {
        let active = self.active_human();
        let locked = seat::is_locked_at(&self.seat_path);
        if active.is_some() && !locked {
            // Its jail, mounts and process entry are of no use to anyone.
            self.screen = None;
            return self.launcher.teardown(&Jail::screen().name);
        }
        if let Some(s) = &mut self.screen {
            s.early = s.early_now();
        }
        eprintln!("ostiarius: the {} screen ended: opening another", if active.is_some() { "lock" } else { "login" });
        self.clear(&Jail::screen().name);
        self.open_screen(active.as_deref()).map(|_| ())
    }

    /// Part `i` of `human`'s session has ended, which it never does by
    /// itself: launch it again, with their apps left as they are. This goes
    /// on until they sign out, locked too. While somebody else is in front it
    /// waits until they are back: a window manager launched now would take
    /// the sockets of the one in front (forum.md §3).
    fn part_ended(&mut self, human: &str, i: usize) -> Result<(), String> {
        let in_front = self.active_human().as_deref() == Some(human);
        let Some(part) = self.sessions.get_mut(human).and_then(|parts| parts.get_mut(i)) else { return Ok(()) };
        if part.down {
            return Ok(()); // ended by us, and cleared away
        }
        part.run.early = part.run.early_now();
        part.down = true;
        let (app_id, jail) = (part.spec.app_id.clone(), part.jail.name.clone());
        eprintln!("ostiarius: {app_id} of {human}'s session ended: launching it again{}",
            if in_front { "" } else { " when they are back" });
        self.clear(&jail);
        if in_front { self.launch_part(human, i) } else { Ok(()) }
    }

    /// There is one window manager at a time, `human`'s: it serves the bar,
    /// the dock and the apps at paths that name nobody. Those of the others
    /// end here, and are launched again when their person is back; their
    /// apps, and the rest of their desktop, run on.
    fn rest_other_window_managers(&mut self, human: &str) {
        let mut jails = Vec::new();
        for (_, parts) in self.sessions.iter_mut().filter(|(h, _)| *h != human) {
            for p in parts.iter_mut().filter(|p| p.spec.app_id == WINDOW_MANAGER && !p.down) {
                p.down = true;
                p.run.early = 0;
                jails.push(p.jail.name.clone());
            }
        }
        for jail in jails {
            self.clear(&jail);
        }
    }

    /// Launch part `i` of `human`'s session, which has ended, again.
    fn launch_part(&mut self, human: &str, i: usize) -> Result<(), String> {
        let Some(part) = self.sessions.get(human).and_then(|parts| parts.get(i)) else { return Ok(()) };
        let spec = part.spec.clone();
        let (run, r) = self.run(&spec, part.run.early);
        let Some(part) = self.sessions.get_mut(human).and_then(|parts| parts.get_mut(i)) else { return Ok(()) };
        part.run = run;
        part.down = false;
        let r = r.map(|jail| part.jail = jail);
        let jail = part.jail.clone();
        self.watch(&spec.app_id, jail, run);
        r
    }

    /// What is left of one that ended goes: its jail, its mounts.
    fn clear(&mut self, jail: &str) {
        if let Err(e) = self.launcher.teardown(jail) {
            eprintln!("ostiarius: the jail {jail} could not be cleared, its mounts may stop the next launch: {e}");
        }
    }

    /// Authenticate a credential → the human user ([`check_passcode`]): against
    /// their Arca store, or for a person without one through PAM, which
    /// portcullisd runs: it alone reads `master.passwd`.
    ///
    /// SETTLED — we use **only PAM's `auth` + `account` facilities** (verify *who*
    /// the human is and *whether* they may log in — both model-agnostic). We do
    /// **not** use the PAM `session` facility: it is built for the traditional
    /// "one login = one process tree running as the human's uid" model and
    /// decorates *that* process (env, limits, home, lastlog, the seat). Atrium has
    /// no such process — a session is the seat-bound set of the human's apps, each
    /// launched by jaild in its own jail under a *dedicated* uid (the human is the
    /// owner, not the uid; authorization is by capability). So session
    /// establishment is Atrium's own: the **seat** primitive + the **jaild**-
    /// launched, capability-gated components; per-component env/limits/jail/uid come
    /// from the **manifest + Portcullis**, not `pam_open_session`; login audit is
    /// native (insula-logd / Tessera). PAM says *who walked in*; jaild + the seat +
    /// capabilities decide what running as them means.
    pub fn authenticate(&self, user: &str, password: &str) -> Result<String, String> {
        // The launcher seam: the production JaildLauncher forwards to the
        // portcullisd broker, demo launchers use the trait's default stub. See
        // docs/spec/ostiarius-privsep.md.
        check_passcode(self.arca.as_deref(), user, password, |u, p| self.launcher.verify_credential(u, p))
    }

    /// Post-auth: make `human` the active session. Binds the seat to them; if they
    /// have no live session yet, launch their layer (via the TCB, as the human;
    /// only Forum gets `window-management`). If they already have one — a
    /// fast-user-switch — just rebind: their session is reactivated, and whoever was
    /// active stays ALIVE but detached (the seat now points elsewhere), all but
    /// their window manager. So a second
    /// `login` does not tear the first session down — that is FUS.
    pub fn login(&mut self, human: &str, frontend: Frontend) -> Result<(), String> {
        seat::set_active_at(&self.seat_path, human).map_err(|e| format!("bind seat: {e}"))?;
        let _ = seat::set_locked_at(&seat::locked_path(&self.seat_path), None);
        self.rest_other_window_managers(human);
        if !self.sessions.contains_key(human) {
            let mut parts = Vec::new();
            // Launch each session component; a single one failing (e.g. audio with
            // no device) must not abort the whole desktop — log it and carry on,
            // recording only what actually launched (so teardown matches).
            for s in session_layer(human, frontend) {
                match self.run(&s, 0) {
                    (run, Ok(jail)) => {
                        // A shell that ends was left by the person.
                        if frontend == Frontend::Gui {
                            self.watch(&s.app_id, jail.clone(), run);
                        }
                        parts.push(Part { spec: s, run, jail, down: false });
                    }
                    (_, Err(e)) => eprintln!("ostiarius: session component {} failed: {e}", s.app_id),
                }
            }
            self.sessions.insert(human.to_string(), parts);
            // After the session's own components, so a bar app finds the bar.
            if let Err(e) = self.launcher.start_background(human) {
                eprintln!("ostiarius: background apps for {human}: {e}");
            }
            return Ok(());
        }
        for i in 0..self.sessions.get(human).map_or(0, Vec::len) {
            if self.sessions.get(human).is_some_and(|parts| parts[i].down) {
                if let Err(e) = self.launch_part(human, i) {
                    eprintln!("ostiarius: a part of {human}'s session: {e}");
                }
            }
        }
        Ok(())
    }

    /// Logout the *active* session: tear it down + remove it; the seat unbinds
    /// (back to the login screen). Other humans' sessions stay alive (detached).
    pub fn logout(&mut self) -> Result<(), String> {
        if let Some(active) = self.active_human() {
            // The person's processes stop first: locking Arca drops their
            // personas' folder keys (tessera-encryption.md §10, E4.6), and
            // the kernel flushes those folders as each key goes, so nothing
            // of theirs should still be writing.
            if let Some(parts) = self.sessions.remove(&active) {
                for p in parts {
                    let _ = self.launcher.teardown(&p.jail.name);
                }
            }
            // Their apps' overlays too: the images are in their key groups
            // (E6). What stays in use is flushed as the keys go.
            if let Err(e) = self.launcher.session_ended(&active) {
                eprintln!("ostiarius: logout of {active}: {e}");
            }
            self.sleep_locked_personas.remove(&active);
            self.lock_personas_on_sleep.remove(&active);
            self.lock_secrets(&active);
        }
        seat::set_active_at(&self.seat_path, "").map_err(|e| format!("unbind seat: {e}"))?;
        let _ = seat::set_locked_at(&seat::locked_path(&self.seat_path), None);
        Ok(())
    }

    /// Lock the active session (the lock screen is up) or unlock it after
    /// the human re-authenticated. Readers of the lock file act on it:
    /// removable media is unmounted while locked (device-assignment.md §4.6).
    pub fn set_locked(&self, locked: bool) -> Result<(), String> {
        let who = if locked { self.active_human() } else { None };
        if locked && who.is_none() {
            return Err("no active session to lock".into());
        }
        seat::set_locked_at(&seat::locked_path(&self.seat_path), who.as_deref()).map_err(|e| format!("session lock: {e}"))
    }

    /// The lock screen (docs/spec/lock-screen.md): lock the active session
    /// and show vestibulum in lock mode over it. frescod hides the session
    /// as soon as the lock file names its user, before the lock screen is
    /// up. If the lock screen cannot be launched the lock is lifted again
    /// and the error returned: a lock with nothing to unlock it would shut
    /// the user out. Locking a locked session does nothing.
    pub fn lock_screen(&mut self) -> Result<(), String> {
        if seat::is_locked_at(&self.seat_path) {
            return Ok(());
        }
        let user = self.active_human().ok_or("no active session to lock")?;
        self.set_locked(true)?;
        // The login screen's jail from boot, or the last lock's, goes first.
        let _ = self.launcher.teardown(&Jail::screen().name);
        if let Err(e) = self.open_screen(Some(&user)) {
            let _ = self.set_locked(false);
            return Err(format!("lock screen: {e}"));
        }
        Ok(())
    }

    /// The humans with a live session right now (active + any detached).
    pub fn live_sessions(&self) -> Vec<&str> {
        self.sessions.keys().map(|s| s.as_str()).collect()
    }

    /// The active human session, if any (the seat's bound user).
    pub fn active_human(&self) -> Option<String> {
        seat::active_at(&self.seat_path)
    }

    /// Configure the set of named personas for `user` (default: active session user)
    /// that must close their apps, unmount overlays, drop Tessera keys, and lock in
    /// Arca before system suspend (Decision D2).
    pub fn set_lock_personas_on_sleep(
        &mut self,
        user: Option<&str>,
        personas: Vec<String>,
    ) -> Result<(), String> {
        let target = match user {
            Some(u) if !u.is_empty() => u.to_string(),
            Some(_) => return Err("user must be non-empty".into()),
            None => self.active_human().ok_or("no active session")?,
        };
        if !target.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            || target == ".."
            || target.len() > 64
        {
            return Err("invalid user token".into());
        }
        if personas.len() > MAX_LOCK_PERSONAS {
            return Err(format!("at most {MAX_LOCK_PERSONAS} personas may lock on sleep"));
        }
        for p in &personas {
            if !portcullis_peer::valid_person_persona(p) {
                return Err(format!("invalid named persona {p:?}"));
            }
        }
        let mut normalized = personas;
        normalized.sort();
        normalized.dedup();
        if normalized.is_empty() {
            self.lock_personas_on_sleep.remove(&target);
        } else {
            self.lock_personas_on_sleep.insert(target, normalized);
        }
        Ok(())
    }

    /// Suspend the system (S3 / S0ix / PSCI).
    ///
    /// Enforces D2: when an unlocked human session is active, locks the screen
    /// first (`lock_screen()`, which unmounts removable Capsa media via
    /// `dispensatord` and hides unlocked surfaces) and refuses suspend if
    /// locking fails. When optional named personas are configured with
    /// lock-on-sleep, closes their apps, drops their Tessera keys (`TKEY_DROP`),
    /// and locks them in Arca before suspending (failing closed on error).
    pub fn suspend(&mut self) -> Result<(), String> {
        if self.active_human().is_some() && !seat::is_locked_at(&self.seat_path) {
            self.lock_screen()
                .map_err(|e| format!("refusing suspend without lock: {e}"))?;
        }
        if let Some(active) = self.active_human() {
            let personas = self
                .lock_personas_on_sleep
                .get(&active)
                .cloned()
                .unwrap_or_default();
            if !personas.is_empty() {
                if self.arca.is_none() {
                    return Err("refusing suspend: arca is not configured to lock configured personas".into());
                }
                for persona in personas {
                    self.launcher
                        .persona_ended(&active, &persona)
                        .map_err(|e| format!("refusing suspend: close persona {persona}: {e}"))?;
                    self.arca
                        .as_ref()
                        .unwrap()
                        .lock_persona(&active, &persona)
                        .map_err(|e| format!("refusing suspend: lock persona {persona} in arca: {e:?}"))?;
                    let locked_list = self.sleep_locked_personas.entry(active.clone()).or_default();
                    if !locked_list.contains(&persona) {
                        locked_list.push(persona);
                    }
                }
            }
        }
        self.power.suspend()
    }

    /// Reboot the host cleanly.
    pub fn reboot(&mut self) -> Result<(), String> {
        self.power.reboot()
    }

    /// Power off the host cleanly.
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.power.shutdown()
    }

    /// Set the baseline scheduler power policy (`kern.sched.power_policy`, `0..=10`).
    pub fn set_power_policy(&mut self, policy: u8) -> Result<(), String> {
        power::validate_power_policy(policy)?;
        self.power.set_power_policy(policy)
    }

    /// Set the system-wide Laminar energy cap (`kern.sched.energy_cap_mw`).
    pub fn set_energy_cap_mw(&mut self, cap_mw: u64) -> Result<(), String> {
        power::validate_energy_cap_mw(cap_mw)?;
        self.power.set_energy_cap_mw(cap_mw)
    }

    /// Set panel backlight brightness percentage (`0..=100`).
    pub fn set_backlight(&mut self, percent: u8) -> Result<(), String> {
        power::validate_backlight_percent(percent)?;
        self.power.set_backlight(percent)
    }
}

/// The control wire: vestibulum hands an authenticated login to ostiarius, and
/// asks for logout. Newline-delimited JSON over a Unix socket (the workspace IPC
/// shape), peer-gated by `getpeereid` — only the trusted login UI may drive it.
pub mod verify;
pub mod sigillum;
pub mod recovery;
pub mod gpu_trial;
pub mod power;

pub mod control {
    use super::{Frontend, Launcher, Ostiarius};
    use serde::{Deserialize, Serialize};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    pub enum Request {
        /// vestibulum forwards a credential + which frontend it is.
        Login { user: String, password: String, frontend: Frontend },
        /// End the active session.
        Logout,
        /// The lock screen went up over the active session.
        Lock,
        /// The active session's human re-authenticated at the lock screen.
        Unlock { password: String },
        /// The lock screen's "use a security key": Sigillum's sheet for the
        /// active user (an enrolled key, or the passcode there).
        UnlockWithKey,
        /// Settings' "Add a security key" for the active, unlocked session.
        EnrolKey { name: String },
        /// Lock active session (if any) and enter system sleep (S3 / S0ix).
        Suspend,
        /// Clean system reboot.
        Reboot,
        /// Clean system power-off.
        Shutdown,
        /// Set `kern.sched.power_policy` (`0..=10`).
        SetPowerPolicy { policy: u8 },
        /// Set `kern.sched.energy_cap_mw` (`0` = uncapped).
        SetEnergyCapMw { cap_mw: u64 },
        /// Set `/dev/backlight/*` brightness percentage (`0..=100`).
        SetBacklight { percent: u8 },
        /// Configure named personas that close and lock in Arca/Tessera before sleep.
        SetLockPersonasOnSleep {
            #[serde(default)]
            user: Option<String>,
            personas: Vec<String>,
        },
        /// Ostiarius to itself ([`watch`]): that login or lock screen, or
        /// part of a desktop, has ended.
        Ended { nth: u64 },
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(tag = "status", rename_all = "snake_case")]
    pub enum Response {
        Ok { active: Option<String> },
        Err { message: String },
    }

    /// What a peer of the control socket may ask.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Access {
        /// The trusted login UI (vestibulum): everything.
        Full,
        /// Unprivileged power policy authority (`_moderamen` / root): screen
        /// lock and host power/sleep/backlight/sysctl actuation, never login or
        /// credential verification.
        Power,
        /// Ostiarius's own threads: `lock`, passed on from its lock socket for
        /// an app of the active session (Forum's Lock button), whose worst
        /// case is a locked screen, and `ended`.
        Own,
    }

    /// [`handle`] for a peer with `access`.
    pub fn handle_as<L: Launcher>(ost: &mut Ostiarius<L>, access: Access, req: Request) -> Response {
        match access {
            Access::Full => {
                if matches!(req, Request::Ended { .. }) {
                    return Response::Err { message: "ostiarius sees that itself".into() };
                }
                handle(ost, req)
            }
            Access::Power => {
                if !matches!(
                    req,
                    Request::Lock
                        | Request::Suspend
                        | Request::Reboot
                        | Request::Shutdown
                        | Request::SetPowerPolicy { .. }
                        | Request::SetEnergyCapMw { .. }
                        | Request::SetBacklight { .. }
                        | Request::SetLockPersonasOnSleep { .. }
                ) {
                    return Response::Err {
                        message: "request not permitted for power peer".into(),
                    };
                }
                handle(ost, req)
            }
            Access::Own => {
                if !matches!(req, Request::Lock | Request::Ended { .. }) {
                    return Response::Err {
                        message: "only lock and ended are allowed here".into(),
                    };
                }
                handle(ost, req)
            }
        }
    }

    /// Handle one request against the orchestrator. Pure of the socket — the unit
    /// of behavior the daemon loop wraps. Login authenticates then establishes the
    /// session; logout tears it down.
    pub fn handle<L: Launcher>(ost: &mut Ostiarius<L>, req: Request) -> Response {
        let r = match req {
            Request::Login { user, password, frontend } => ost
                .authenticate(&user, &password)
                .and_then(|human| {
                    ost.unlock_secrets(&human, &password);
                    ost.login(&human, frontend)
                }),
            // Then the login screen, for the next person. One that can't open
            // is tried again (`ended`): the sign-out itself is done.
            Request::Logout => ost.logout().map(|()| {
                if let Err(e) = ost.boot() {
                    eprintln!("ostiarius: login screen after the sign-out: {e}");
                }
            }),
            Request::Ended { nth } => ost.ended(nth),
            Request::Lock => ost.lock_screen(),
            Request::Unlock { password } => match ost.active_human() {
                None => Err("no active session".into()),
                Some(active) => ost.authenticate(&active, &password).and_then(|human| {
                    if human == active {
                        ost.set_locked(false)?;
                        ost.unlock_sleep_personas(&active);
                        Ok(())
                    } else {
                        Err("not the session's user".into())
                    }
                }),
            },
            Request::UnlockWithKey => ost.unlock_with_sigillum(),
            Request::EnrolKey { name } => ost.enrol_key(&name),
            Request::Suspend => ost.suspend(),
            Request::Reboot => ost.reboot(),
            Request::Shutdown => ost.shutdown(),
            Request::SetPowerPolicy { policy } => ost.set_power_policy(policy),
            Request::SetEnergyCapMw { cap_mw } => ost.set_energy_cap_mw(cap_mw),
            Request::SetBacklight { percent } => ost.set_backlight(percent),
            Request::SetLockPersonasOnSleep { user, personas } => {
                ost.set_lock_personas_on_sleep(user.as_deref(), personas)
            }
        };
        match r {
            Ok(()) => Response::Ok { active: ost.active_human() },
            Err(message) => Response::Err { message },
        }
    }

    /// The connecting peer, via `getpeereid` → the launch registry: the
    /// trusted login UI (`org.atrium.vestibulum`, owned by `_login`) gets
    /// everything; `_moderamen` (or root) gets `Power`; ostiarius's own uid
    /// (its lock socket passing on a `lock`, its watch) gets `Own`; anyone else nothing.
    fn peer_access(stream: &UnixStream) -> Option<Access> {
        use std::os::fd::AsRawFd;
        let (uid, _) = portcullis_peer::uid_gid(stream.as_raw_fd()).ok()?;
        // SAFETY: geteuid has no preconditions.
        if uid == unsafe { libc::geteuid() } {
            return Some(Access::Own);
        }
        if uid == 0 || uid == crate::power::configured_moderamen_uid() {
            return Some(Access::Power);
        }
        // An unreadable registry grants nothing.
        let reg = portcullis_peer::AppRegistry::load(portcullis_peer::DEFAULT_REGISTRY).ok()?;
        let p = portcullis_peer::resolve(stream.as_raw_fd(), &reg).ok()?;
        (p.app_id.as_deref() == Some("org.atrium.vestibulum") && p.user == "_login").then_some(Access::Full)
    }

    /// ostiarius's lock socket (docs/spec/lock-screen.md §2): what an app
    /// holding `session-lock` (Forum's bar) reaches, in its own directory
    /// so nothing else of ostiarius's is mounted with it.
    pub const LOCK_SOCK: &str = "/atrium/sockets/ostiarius-lock/lock.sock";

    /// Serve [`LOCK_SOCK`] (or `lock_sock`) on a thread: one JSON line,
    /// `{"op":"lock"}`, passed on to the control socket at `control_sock`
    /// as ostiarius's own uid ([`Access::Own`]), and its answer passed back. Anything else is refused
    /// here. Anyone may connect: the worst they can do is lock the screen.
    pub fn spawn_lock_socket(lock_sock: String, control_sock: String) {
        let _ = std::thread::Builder::new().name("ostiarius-lock".into()).spawn(move || {
            let _ = std::fs::remove_file(&lock_sock);
            let listener = match UnixListener::bind(&lock_sock) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("ostiarius: lock socket {lock_sock}: {e}");
                    return;
                }
            };
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&lock_sock, std::fs::Permissions::from_mode(0o666));
            }
            for conn in listener.incoming().flatten() {
                let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut line = String::new();
                let mut r = BufReader::new(std::io::Read::take(&conn, 256));
                let _ = r.read_line(&mut line);
                let answer = match serde_json::from_str::<Request>(line.trim()) {
                    Ok(Request::Lock) => tell_self(&control_sock, &Request::Lock)
                        .unwrap_or_else(|e| Response::Err { message: format!("lock: {e}") }),
                    _ => Response::Err { message: "only lock is served here".into() },
                };
                let mut body = serde_json::to_vec(&answer).unwrap_or_default();
                body.push(b'\n');
                let _ = (&conn).write_all(&body);
            }
        });
    }

    /// One request to our own control socket.
    fn tell_self(control_sock: &str, req: &Request) -> std::io::Result<Response> {
        let s = UnixStream::connect(control_sock)?;
        let mut body = serde_json::to_vec(req)?;
        body.push(b'\n');
        (&s).write_all(&body)?;
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line)?;
        serde_json::from_str(line.trim()).map_err(std::io::Error::other)
    }

    /// The daemon's [`crate::Watch`]: a thread for each launch, which has
    /// `wait` block until that component has ended, lets the pause go by and
    /// tells the control socket. A `wait` that fails (portcullisd is away, and
    /// with it every component) and a control socket that isn't served yet
    /// are tried again each second.
    pub fn watch(
        control_sock: String,
        wait: impl Fn(&crate::Jail) -> Result<(), String> + Send + Sync + 'static,
    ) -> crate::Watch {
        const AGAIN: std::time::Duration = std::time::Duration::from_secs(1);
        let wait = std::sync::Arc::new(wait);
        Box::new(move |launched| {
            let (wait, control_sock) = (wait.clone(), control_sock.clone());
            let app_id = launched.app_id.clone();
            let watcher = std::thread::Builder::new().name("ostiarius-watch".into()).spawn(move || {
                while wait(&launched.jail).is_err() {
                    std::thread::sleep(AGAIN);
                }
                std::thread::sleep(launched.pause);
                loop {
                    match tell_self(&control_sock, &Request::Ended { nth: launched.nth }) {
                        Ok(Response::Ok { .. }) => return,
                        Ok(Response::Err { message }) => {
                            eprintln!("ostiarius: {}: {message}", launched.app_id);
                            return;
                        }
                        Err(_) => std::thread::sleep(AGAIN),
                    }
                }
            });
            if let Err(e) = watcher {
                eprintln!("ostiarius: no watch over {app_id}, it won't be launched again by itself: {e}");
            }
        })
    }

    /// Maximum inbound line length on `ostiarius.sock` (4 KiB).
    const MAX_CONTROL_LINE: usize = 4096;

    fn read_bounded_line<R: BufRead>(
        reader: &mut R,
        max_len: usize,
    ) -> std::io::Result<Option<String>> {
        let mut out = Vec::new();
        loop {
            let avail = match reader.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if avail.is_empty() {
                if out.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                if out.len().saturating_add(pos) > max_len {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "request line too long",
                    ));
                }
                if let Some(head) = avail.get(..pos) {
                    out.extend_from_slice(head);
                }
                reader.consume(pos + 1);
                break;
            }
            if out.len().saturating_add(avail.len()) > max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request line too long",
                ));
            }
            out.extend_from_slice(avail);
            let n = avail.len();
            reader.consume(n);
        }
        String::from_utf8(out).map(Some).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "request line not UTF-8")
        })
    }

    /// The daemon service loop: listen on `sock_path`, and for each connection from
    /// the trusted login UI, handle newline-delimited JSON requests. `gate` lets a
    /// test bypass the `getpeereid` peer check; production passes
    /// `vestibulum_gate`.
    pub fn serve<L: Launcher>(
        ost: &mut Ostiarius<L>,
        sock_path: &str,
        gate: impl Fn(&UnixStream) -> Option<Access>,
    ) -> std::io::Result<()> {
        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path)?;
        // 0666 so the (jailed, per-app uid) vestibulum can connect to this
        // root-owned socket; `gate` (the org.atrium.vestibulum peer check) is the
        // real authorization, the mode just permits the connection. Same pattern
        // as the fresco / forum-ctl / portcullisd sockets.
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o666));
        }
        for conn in listener.incoming() {
            let stream = match conn {
                Ok(s) => s,
                Err(_) => continue,
            };
            let Some(access) = gate(&stream) else {
                eprintln!("ostiarius: refused a peer that is neither vestibulum nor the session's");
                continue;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut writer = stream.try_clone()?;
            let mut reader = BufReader::new(stream);
            loop {
                let line = match read_bounded_line(&mut reader, MAX_CONTROL_LINE) {
                    Ok(Some(l)) => l,
                    Ok(None) => break,
                    Err(e) => {
                        let resp = Response::Err {
                            message: e.to_string(),
                        };
                        let mut body = serde_json::to_vec(&resp).unwrap_or_default();
                        body.push(b'\n');
                        let _ = writer.write_all(&body);
                        break;
                    }
                };
                if line.trim().is_empty() {
                    continue;
                }
                let resp = match serde_json::from_str::<Request>(&line) {
                    Ok(req) => handle_as(ost, access, req),
                    Err(e) => Response::Err { message: format!("bad request: {e}") },
                };
                let mut body = serde_json::to_vec(&resp).unwrap_or_default();
                body.push(b'\n');
                if writer.write_all(&body).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The production peer gate (re-exported for the daemon binary).
    pub fn vestibulum_gate(stream: &UnixStream) -> Option<Access> {
        peer_access(stream)
    }
}

/// Launches session components through the portcullisd BROKER (no longer jaild
/// directly — that needs root). ostiarius runs jailed + non-root as _ostiarius;
/// the broker holds the session-component registry (trust), allocates+registers
/// the per-session uid, forwards CreateJail to jaild, and HOLDS the procdesc.
/// So ostiarius keeps zero of the sig/uid/mount/procdesc machinery it used to.
/// See docs/spec/ostiarius-privsep.md.
pub struct JaildLauncher {
    /// The portcullisd broker socket (the per-cap path mounted into ostiarius's
    /// jail). $BROKER_SOCK overrides; default is the canonical service path.
    pub broker_sock: String,
}

impl Default for JaildLauncher {
    fn default() -> Self {
        JaildLauncher {
            broker_sock: "/atrium/sockets/portcullis.sock".into(),
        }
    }
}

impl Launcher for JaildLauncher {
    fn launch(&mut self, s: &LaunchSpec) -> Result<Jail, String> {
        // De-rooted launch: ask the portcullisd broker to create the session jail.
        // The broker (root TCB) owns the trust (the session.d registry, keyed by
        // the jail name), the uid allocate+register, the CreateJail->jaild forward,
        // and the procdesc hold — so ostiarius, jailed + non-root, sends only the
        // component_id and the owner. The publisher-sig + per-jail-rootfs machinery
        // that lived here is gone (replaced by the operator-curated registry +
        // root-installed component binaries). See docs/spec/ostiarius-privsep.md.
        let resp = self.broker(Request::LaunchSessionComponent {
            component_id: jail_name(&s.app_id),
            owner_name:   s.owner.clone(),
            for_person:   s.for_person.clone(),
        })?;
        match resp {
            Response::SessionComponentLaunched { pid, jail_name, .. } => Ok(Jail { name: jail_name, pid }),
            Response::Error { message } => Err(format!("broker launch: {message}")),
            other => Err(format!("broker launch: {other:?}")),
        }
    }

    fn teardown(&mut self, jail: &str) -> Result<(), String> {
        match self.broker(Request::TeardownSessionComponent { jail_name: jail.to_string() })? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(format!("broker teardown: {message}")),
            other => Err(format!("broker teardown: {other:?}")),
        }
    }

    fn session_ended(&mut self, user: &str) -> Result<(), String> {
        match self.broker(Request::SessionEnded { user: user.to_string(), persona: None })? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(format!("broker session end: {message}")),
            other => Err(format!("broker session end: {other:?}")),
        }
    }

    fn persona_ended(&mut self, user: &str, persona: &str) -> Result<(), String> {
        match self.broker(Request::SessionEnded {
            user: user.to_string(),
            persona: Some(persona.to_string()),
        })? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(format!("broker persona end: {message}")),
            other => Err(format!("broker persona end: {other:?}")),
        }
    }

    fn start_background(&mut self, user: &str) -> Result<(), String> {
        match self.broker(Request::StartBackground { owner: user.to_string() })? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(format!("broker start background: {message}")),
            other => Err(format!("broker start background: {other:?}")),
        }
    }

    fn verify_credential(&self, user: &str, password: &str) -> Result<String, String> {
        // Forward to the broker: portcullisd (root) runs PAM and reads shadow;
        // this jailed ostiarius never can. Empty-check first to avoid a round-trip.
        if user.is_empty() || password.is_empty() {
            return Err("authentication failed".into());
        }
        match self.broker(Request::VerifyCredential {
            user: user.to_string(), password: password.to_string(),
        })? {
            Response::CredentialVerified { user } => Ok(user),
            Response::Error { message } => Err(message),
            other => Err(format!("broker verify: {other:?}")),
        }
    }
}

use portcullis_ipc::{Request, Response};

impl JaildLauncher {
    /// Blocks until the component in `jail` has ended; at once if there is
    /// none, or a later one has the name.
    pub fn await_end(&self, jail: &Jail) -> Result<(), String> {
        match self.broker(Request::AwaitSessionComponent { jail_name: jail.name.clone(), pid: jail.pid })? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(format!("broker await: {message}")),
            other => Err(format!("broker await: {other:?}")),
        }
    }

    /// One broker round-trip: connect, Hello-handshake, send `req`, return the
    /// reply. portcullisd getpeereids the caller — only `_ostiarius` (holding the
    /// `session_launch` cap) is served the session verbs.
    fn broker(&self, req: Request) -> Result<Response, String> {
        use portcullis_ipc::{round_trip, PROTO_VERSION};
        use std::os::unix::net::UnixStream;
        let mut c = UnixStream::connect(&self.broker_sock)
            .map_err(|e| format!("connect broker {}: {e}", self.broker_sock))?;
        match round_trip(&mut c, &Request::Hello { version: PROTO_VERSION }) {
            Ok(Response::Hello { .. }) => {}
            other => return Err(format!("broker handshake: {other:?}")),
        }
        round_trip(&mut c, &req).map_err(|e| format!("broker send: {e}"))
    }
}

/// What session.d calls a component, and the login screen's jail with it. A
/// person's jail has the name the broker answers its launch with.
fn jail_name(app_id: &str) -> String {
    format!("app-{}", app_id.replace(['.', '/'], "-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Session apps get a REAL per-jail root (the §9.1 isolation fix), not "/".
    #[test]
    fn session_apps_get_a_real_jail_root() {
        let s = spec("org.atrium.vestibulum", "_login", "vestibulum", &[], vec!["graphics"]);
        assert_ne!(s.jail_path, "/", "no more path=/ — must be a real root");
        assert!(s.jail_path.starts_with(JAILS_DIR));
        assert!(s.jail_path.ends_with("org.atrium.vestibulum"));
    }

    /// The name the broker gives a launch's jail.
    fn jail_of(s: &LaunchSpec) -> String {
        if s.owner == "_login" { jail_name(&s.app_id) } else { format!("{}-{}", jail_name(&s.app_id), s.owner) }
    }

    /// A recording launcher — proves the orchestration without a live jaild.
    #[derive(Default)]
    struct MockLauncher {
        launched: Vec<LaunchSpec>,
        torn_down: Vec<String>,
        /// Users whose session end was told, and how many teardowns came
        /// before it.
        ended: Vec<(String, usize)>,
        /// Personas quiesced before sleep.
        persona_ended: Vec<(String, String)>,
        /// Users whose background apps were asked for, and how many
        /// launches came before it.
        background: Vec<(String, usize)>,
    }
    impl Launcher for MockLauncher {
        fn launch(&mut self, s: &LaunchSpec) -> Result<Jail, String> {
            self.launched.push(s.clone());
            Ok(Jail { name: jail_of(s), pid: self.launched.len() as i32 })
        }
        fn teardown(&mut self, app: &str) -> Result<(), String> {
            self.torn_down.push(app.to_string());
            Ok(())
        }
        fn session_ended(&mut self, user: &str) -> Result<(), String> {
            self.ended.push((user.to_string(), self.torn_down.len()));
            Ok(())
        }
        fn persona_ended(&mut self, user: &str, persona: &str) -> Result<(), String> {
            self.persona_ended.push((user.to_string(), persona.to_string()));
            Ok(())
        }
        fn start_background(&mut self, user: &str) -> Result<(), String> {
            self.background.push((user.to_string(), self.launched.len()));
            Ok(())
        }
    }

    fn seat_file(tag: &str) -> String {
        // A directory each: the lock file sits beside the seat file.
        let d = format!("/tmp/ostiarius-test-{}-{}", std::process::id(), tag);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        format!("{d}/active-session")
    }

    #[test]
    fn boot_requests_only_the_login_ui() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("boot"));
        o.boot().unwrap();
        assert!(o.active_human().is_none(), "no session at boot");
        assert_eq!(o.launcher.launched.len(), 1);
        assert_eq!(o.launcher.launched[0].app_id, "org.atrium.vestibulum");
        assert_eq!(o.launcher.torn_down, ["app-org-atrium-vestibulum"], "one left from before goes first");
        assert!(!o.launcher.launched[0].caps.contains(&"window-management"));
    }

    #[test]
    fn login_binds_the_seat_and_launches_the_gui_layer_as_the_human() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("gui"));
        o.login("alice", Frontend::Gui).unwrap();
        assert_eq!(o.active_human().as_deref(), Some("alice"), "seat bound to the human");
        let apps: Vec<_> = o.launcher.launched.iter().map(|s| s.app_id.as_str()).collect();
        assert!(apps.contains(&"org.atrium.forum-wm"));
        assert!(!apps.contains(&"org.atrium.choragus"), "choragusd is a system service, not a session component");
        assert!(o.launcher.launched.iter().all(|s| s.owner == "alice"), "all run as the human");
    }

    #[test]
    fn only_forum_carries_window_management() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("wm"));
        o.login("alice", Frontend::Gui).unwrap();
        let wm: Vec<_> = o.launcher.launched.iter().filter(|s| s.caps.contains(&"window-management")).collect();
        assert_eq!(wm.len(), 1);
        assert_eq!(wm[0].app_id, "org.atrium.forum-wm");
    }

    #[test]
    fn cli_login_launches_a_zsh_console_shell_in_the_jail_no_forum() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("cli"));
        o.login("alice", Frontend::Cli).unwrap();
        assert_eq!(o.active_human().as_deref(), Some("alice"));
        assert_eq!(o.launcher.launched.len(), 1);
        let sh = &o.launcher.launched[0];
        assert_eq!(sh.app_id, "org.atrium.console-shell");
        assert_eq!(sh.bin, "/usr/local/bin/zsh", "the decided shell");
        assert_eq!(sh.owner, "alice", "in the human's session jail, not root");
        assert!(!o.launcher.launched.iter().any(|s| s.app_id == "org.atrium.forum-wm"), "no graphics on the CLI path");
    }

    #[test]
    fn auth_rejects_empty_credentials() {
        let o = Ostiarius::new(MockLauncher::default());
        assert!(o.authenticate("", "x").is_err());
        assert!(o.authenticate("alice", "").is_err());
        assert_eq!(o.authenticate("alice", "pw").unwrap(), "alice");
    }

    #[test]
    fn logout_tears_down_and_unbinds() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("logout"));
        o.login("alice", Frontend::Gui).unwrap();
        o.logout().unwrap();
        assert!(o.active_human().is_none(), "seat unbound → back to login");
        assert!(o.launcher.torn_down.contains(&"app-org-atrium-forum-wm-alice".to_string()), "Forum torn down");
        let n = o.launcher.torn_down.len();
        assert_eq!(o.launcher.ended, vec![("alice".to_string(), n)], "then her apps stop, before Arca locks");
    }

    #[test]
    fn fus_keeps_both_sessions_alive_and_the_seat_selects_the_active_one() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("fus"));
        o.login("alice", Frontend::Gui).unwrap();
        let after_alice = o.launcher.launched.len();
        o.login("bob", Frontend::Gui).unwrap(); // fast-user-switch to bob
        assert_eq!(o.active_human().as_deref(), Some("bob"), "seat now points at bob");
        let mut live = o.live_sessions();
        live.sort();
        assert_eq!(live, vec!["alice", "bob"], "BOTH sessions alive — alice not torn down");
        assert_eq!(o.launcher.torn_down, ["app-org-atrium-forum-wm-alice"], "only her window manager rests");
        assert!(o.launcher.launched.len() > after_alice, "bob's layer was launched");
    }

    #[test]
    fn background_apps_start_once_per_session_after_its_components() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("bg"));
        o.login("alice", Frontend::Gui).unwrap();
        let n = o.launcher.launched.len();
        assert_eq!(o.launcher.background, vec![("alice".to_string(), n)], "after the bar is up");
        o.login("bob", Frontend::Gui).unwrap();
        o.login("alice", Frontend::Gui).unwrap();
        assert_eq!(o.launcher.background.iter().filter(|(u, _)| u == "alice").count(), 1, "a switch back asks nothing again");
        o.logout().unwrap();
        o.login("alice", Frontend::Gui).unwrap();
        assert_eq!(o.launcher.background.iter().filter(|(u, _)| u == "alice").count(), 2, "a new session asks again");
    }

    #[test]
    fn switching_back_to_a_live_session_relaunches_its_window_manager_only() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("fus2"));
        o.login("alice", Frontend::Gui).unwrap();
        o.login("bob", Frontend::Gui).unwrap();
        let n = o.launcher.launched.len();
        o.login("alice", Frontend::Gui).unwrap(); // switch back to alice's live session
        assert_eq!(o.active_human().as_deref(), Some("alice"));
        let again: Vec<_> = o.launcher.launched[n..].iter().map(|s| (s.app_id.as_str(), s.owner.as_str())).collect();
        assert_eq!(again, [(WINDOW_MANAGER, "alice")], "the rest of alice's session is live");
    }

    #[test]
    fn logout_drops_only_the_active_session() {
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("fus3"));
        o.login("alice", Frontend::Gui).unwrap();
        o.login("bob", Frontend::Gui).unwrap(); // bob active
        o.logout().unwrap(); // logs bob out
        assert!(o.active_human().is_none(), "seat unbound → login screen");
        assert_eq!(o.live_sessions(), vec!["alice"], "alice's detached session survives");
    }

    #[test]
    fn control_handle_login_then_logout() {
        use crate::control::{handle, Request, Response};
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("ctl"));
        let login = Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui };
        assert_eq!(handle(&mut o, login), Response::Ok { active: Some("alice".into()) });
        assert!(o.launcher.launched.iter().any(|s| s.app_id == "org.atrium.forum-wm"));
        assert_eq!(handle(&mut o, Request::Logout), Response::Ok { active: None });
    }

    #[test]
    fn control_lock_and_unlock() {
        use crate::control::{handle, Request, Response};
        let path = seat_file("lock");
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(path.clone());
        assert!(matches!(handle(&mut o, Request::Lock), Response::Err { .. }), "nothing to lock");
        let login = Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui };
        handle(&mut o, login);
        assert_eq!(handle(&mut o, Request::Lock), Response::Ok { active: Some("alice".into()) });
        assert!(seat::is_locked_at(&path));
        // The dev stub refuses an empty credential.
        assert!(matches!(handle(&mut o, Request::Unlock { password: "".into() }), Response::Err { .. }));
        assert!(seat::is_locked_at(&path), "still locked");
        handle(&mut o, Request::Unlock { password: "pw".into() });
        assert!(!seat::is_locked_at(&path));
        handle(&mut o, Request::Lock);
        handle(&mut o, Request::Logout);
        assert!(!seat::is_locked_at(&path), "logout clears the lock");
    }

    #[test]
    fn lock_shows_the_lock_screen_and_only_lock_is_open_to_the_session() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("lockui");
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(path.clone());
        handle_as(&mut o, Access::Full, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        assert_eq!(handle_as(&mut o, Access::Own, Request::Lock), Response::Ok { active: Some("alice".into()) });
        assert!(seat::is_locked_at(&path));
        let v = o.launcher.launched.last().unwrap();
        assert_eq!((v.app_id.as_str(), v.owner.as_str()), ("org.atrium.vestibulum", "_login"));
        assert_eq!(v.for_person.as_deref(), Some("alice"));
        assert!(o.launcher.torn_down.contains(&"app-org-atrium-vestibulum".to_string()), "the old login screen goes first");
        // Locking again launches nothing more.
        let n = o.launcher.launched.len();
        handle_as(&mut o, Access::Own, Request::Lock);
        assert_eq!(o.launcher.launched.len(), n);
        // The session may lock, never unlock or log out.
        for r in [Request::Unlock { password: "pw".into() }, Request::UnlockWithKey, Request::Logout, Request::EnrolKey { name: "k".into() }] {
            assert!(matches!(handle_as(&mut o, Access::Own, r), Response::Err { .. }));
        }
        assert!(seat::is_locked_at(&path) && o.active_human().as_deref() == Some("alice"));
    }

    /// An Ostiarius whose watch notes the screens it is given.
    fn watched(tag: &str) -> (Ostiarius<MockLauncher>, std::rc::Rc<std::cell::RefCell<Vec<Launched>>>) {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let s2 = seen.clone();
        let o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(seat_file(tag))
            .with_watch(Box::new(move |s| s2.borrow_mut().push(s)));
        (o, seen)
    }

    /// The launches of `app` that were watched.
    fn runs(seen: &std::cell::RefCell<Vec<Launched>>, app: &str) -> Vec<Launched> {
        seen.borrow().iter().filter(|l| l.app_id == app).cloned().collect()
    }

    #[test]
    fn a_login_screen_that_ends_is_opened_again_with_longer_pauses() {
        let (mut o, seen) = watched("again");
        o.boot().unwrap();
        for _ in 0..7 {
            let last = runs(&seen, VESTIBULUM).last().unwrap().nth;
            o.ended(last).unwrap();
        }
        let pauses: Vec<u64> = runs(&seen, VESTIBULUM).iter().map(|s| s.pause.as_secs()).collect();
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 32, 32]);
        assert_eq!(o.launcher.launched.len(), 8);
        assert_eq!(o.launcher.torn_down.len(), 8, "each one's jail goes before the next opens");
        // Word of one that was replaced opens nothing.
        o.ended(3).unwrap();
        assert_eq!(o.launcher.launched.len(), 8);
        // After a sign-in it ends because it is done.
        o.login("alice", Frontend::Gui).unwrap();
        let n = o.launcher.launched.len();
        let last = runs(&seen, VESTIBULUM).last().unwrap().nth;
        o.ended(last).unwrap();
        assert_eq!(o.launcher.launched.len(), n);
        assert_eq!(o.launcher.torn_down.len(), 9, "what is left of it goes");
        // The next one starts over with the short pause.
        o.lock_screen().unwrap();
        assert_eq!(runs(&seen, VESTIBULUM).last().unwrap().pause.as_secs(), 1);
    }

    #[test]
    fn a_lock_screen_that_ends_comes_back_as_a_lock_screen() {
        let (mut o, seen) = watched("lockagain");
        o.login("alice", Frontend::Gui).unwrap();
        o.lock_screen().unwrap();
        let nth = runs(&seen, VESTIBULUM).last().unwrap().nth;
        o.ended(nth).unwrap();
        assert_eq!(o.launcher.launched.last().unwrap().for_person.as_deref(), Some("alice"));
        assert!(seat::is_locked_at(&o.seat_path), "still locked");
        assert_eq!(runs(&seen, VESTIBULUM).len(), 2);
    }

    #[test]
    fn a_part_of_the_desktop_that_ends_is_launched_again_until_the_sign_out() {
        let (mut o, seen) = watched("part");
        o.login("alice", Frontend::Gui).unwrap();
        let dock = runs(&seen, "org.atrium.forum-dock").pop().unwrap();
        let n = o.launcher.launched.len();
        o.ended(dock.nth).unwrap();
        assert_eq!(o.launcher.launched.len(), n + 1, "it, and nothing else");
        let again = o.launcher.launched.last().unwrap();
        assert_eq!((again.app_id.as_str(), again.owner.as_str()), ("org.atrium.forum-dock", "alice"));
        assert_eq!(o.launcher.torn_down, ["app-org-atrium-forum-dock-alice"], "what was left of it went first");
        assert_eq!(o.launcher.background.len(), 1, "her apps are not started again");
        // The one that was replaced says nothing more; the new one does,
        // locked too, and its pause grows.
        o.ended(dock.nth).unwrap();
        assert_eq!(o.launcher.launched.len(), n + 1);
        o.lock_screen().unwrap();
        o.ended(runs(&seen, "org.atrium.forum-dock").pop().unwrap().nth).unwrap();
        let pauses: Vec<u64> = runs(&seen, "org.atrium.forum-dock").iter().map(|l| l.pause.as_secs()).collect();
        assert_eq!(pauses, [1, 2, 4]);
        assert_eq!(runs(&seen, "org.atrium.forum-wm").len(), 1);
        o.logout().unwrap();
        let n = o.launcher.launched.len();
        for l in seen.borrow().clone() {
            if l.pause.as_secs() == 4 {
                o.ended(l.nth).unwrap();
            }
        }
        assert_eq!(o.launcher.launched.len(), n, "signed out: it stays gone");
    }

    #[test]
    fn one_persons_dock_that_ends_leaves_the_others_alone() {
        let (mut o, seen) = watched("twodocks");
        let dock = "org.atrium.forum-dock";
        o.login("alice", Frontend::Gui).unwrap();
        o.login("bob", Frontend::Gui).unwrap();
        let docks = runs(&seen, dock);
        let (alices, bobs) = (docks[0].clone(), docks[1].clone());
        assert_ne!(alices.jail.name, bobs.jail.name);
        assert_eq!(o.launcher.torn_down, ["app-org-atrium-forum-wm-alice"], "hers rests while he is in front");
        o.launcher.torn_down.clear();
        // Bob is in front: his comes back at once, in the place of his own.
        o.ended(bobs.nth).unwrap();
        assert_eq!(o.launcher.torn_down, [bobs.jail.name.clone()]);
        assert_eq!(o.launcher.launched.last().unwrap().owner, "bob");
        // Hers goes, and comes back with her: his window manager has the
        // sockets until then.
        let n = o.launcher.launched.len();
        o.ended(alices.nth).unwrap();
        assert_eq!(o.launcher.torn_down, [bobs.jail.name.clone(), alices.jail.name.clone()]);
        assert_eq!(o.launcher.launched.len(), n);
        o.login("bob", Frontend::Gui).unwrap();
        assert_eq!(o.launcher.launched.len(), n, "he misses nothing");
        o.login("alice", Frontend::Gui).unwrap();
        let owners = |o: &Ostiarius<MockLauncher>| o.launcher.launched[n..].iter().map(|s| (s.app_id.clone(), s.owner.clone())).collect::<Vec<_>>();
        assert_eq!(owners(&o), ["org.atrium.forum-wm", dock].map(|a| (a.to_string(), "alice".to_string())), "these two, her window manager first");
        let again = runs(&seen, dock).pop().unwrap();
        assert_eq!((again.jail.name.as_str(), again.pause.as_secs()), (alices.jail.name.as_str(), 2));
        // Each hand-over starts one window manager; that the one it replaced
        // has ended is no news.
        let wm = "org.atrium.forum-wm";
        let hers = runs(&seen, wm).pop().unwrap();
        o.login("bob", Frontend::Gui).unwrap();
        o.ended(hers.nth).unwrap();
        o.login("alice", Frontend::Gui).unwrap();
        assert_eq!(owners(&o)[2..], ["bob", "alice"].map(|h| (wm.to_string(), h.to_string())));
        assert_eq!(runs(&seen, wm).pop().unwrap().pause.as_secs(), 1);
        // Her sign-out ends hers only.
        o.launcher.torn_down.clear();
        o.logout().unwrap();
        assert!(o.launcher.torn_down.iter().all(|j| j.ends_with("-alice")), "{:?}", o.launcher.torn_down);
    }

    #[test]
    fn a_console_shell_that_ends_was_left() {
        let (mut o, seen) = watched("shell");
        o.login("alice", Frontend::Cli).unwrap();
        assert!(seen.borrow().is_empty());
    }

    #[test]
    fn a_screen_that_cannot_open_is_tried_again() {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let s2 = seen.clone();
        let mut o = Ostiarius::new(FailLauncher)
            .with_seat_path(seat_file("nolaunch"))
            .with_watch(Box::new(move |s| s2.borrow_mut().push(s)));
        assert!(o.boot().is_err());
        assert_eq!(seen.borrow().len(), 1);
        assert!(o.ended(1).is_err());
        assert_eq!(seen.borrow().len(), 2);
    }

    #[test]
    fn signing_out_opens_the_login_screen() {
        use crate::control::{handle_as, Access, Request, Response};
        let (mut o, _) = watched("signout");
        o.login("alice", Frontend::Gui).unwrap();
        assert_eq!(handle_as(&mut o, Access::Full, Request::Logout), Response::Ok { active: None });
        let v = o.launcher.launched.last().unwrap();
        assert_eq!((v.app_id.as_str(), v.for_person.as_deref()), ("org.atrium.vestibulum", None));
        for a in [Access::Full, Access::Power] {
            assert!(matches!(handle_as(&mut o, a, Request::Ended { nth: 1 }), Response::Err { .. }));
        }
    }

    #[test]
    fn the_watch_tells_the_control_socket_once_the_component_has_ended() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicU32, Ordering};
        let control = format!("{}.sock", seat_file("watch"));
        let tries = std::sync::Arc::new(AtomicU32::new(0));
        let t2 = tries.clone();
        // The first wait fails: portcullisd was away.
        let watch = crate::control::watch(control.clone(), move |jail| {
            assert_eq!((jail.name.as_str(), jail.pid), ("app-org-atrium-forum-dock-50001", 12));
            if t2.fetch_add(1, Ordering::SeqCst) == 0 { Err("away".into()) } else { Ok(()) }
        });
        let jail = Jail { name: "app-org-atrium-forum-dock-50001".into(), pid: 12 };
        watch(Launched { app_id: "org.atrium.forum-dock".into(), jail, nth: 7, pause: std::time::Duration::ZERO });
        let l = std::os::unix::net::UnixListener::bind(&control).unwrap();
        let (c, _) = l.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&c).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "{\"op\":\"ended\",\"nth\":7}");
        (&c).write_all(b"{\"status\":\"ok\",\"active\":null}\n").unwrap();
        assert_eq!(tries.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_lock_socket_passes_on_lock_and_nothing_else() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        let d = std::env::temp_dir().join(format!("ost-locksock-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let control = d.join("control.sock");
        let lock = d.join("lock.sock");
        let l = UnixListener::bind(&control).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let mut line = String::new();
                BufReader::new(&c).read_line(&mut line).unwrap();
                seen2.lock().unwrap().push(line.trim().to_string());
                (&c).write_all(b"{\"status\":\"ok\",\"active\":\"alice\"}\n").unwrap();
            }
        });
        crate::control::spawn_lock_socket(lock.to_str().unwrap().into(), control.to_str().unwrap().into());
        let ask = |req: &str| {
            for _ in 0..50 {
                if let Ok(s) = UnixStream::connect(&lock) {
                    (&s).write_all(req.as_bytes()).unwrap();
                    let mut line = String::new();
                    BufReader::new(&s).read_line(&mut line).unwrap();
                    return line;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("no lock socket");
        };
        // frescod (viewed.rs) takes a lock as done by this prefix alone:
        // serde's tag first. A reorder must break here, not at the desk.
        assert!(ask("{\"op\":\"lock\"}\n").starts_with("{\"status\":\"ok\""));
        assert!(serde_json::to_string(&crate::control::Response::Ok { active: None }).unwrap().starts_with("{\"status\":\"ok\""));
        assert!(ask("{\"op\":\"unlock_with_key\"}\n").contains("err"));
        assert!(ask("{\"op\":\"ended\",\"nth\":1}\n").contains("err"));
        assert!(ask("{\"op\":\"unlock\",\"password\":\"x\"}\n").contains("err"));
        assert_eq!(*seen.lock().unwrap(), vec!["{\"op\":\"lock\"}"], "only the lock reached the control socket");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A launcher whose launches fail.
    #[derive(Default)]
    struct FailLauncher;
    impl Launcher for FailLauncher {
        fn launch(&mut self, _: &LaunchSpec) -> Result<Jail, String> {
            Err("no jail".into())
        }
        fn teardown(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn no_lock_without_a_lock_screen() {
        let path = seat_file("lockfail");
        let o = Ostiarius::new(FailLauncher).with_seat_path(path.clone());
        seat::set_active_at(&path, "alice").unwrap();
        let mut o = o;
        assert!(o.lock_screen().is_err());
        assert!(!seat::is_locked_at(&path), "lifted again: nothing could unlock it");
    }

    /// Sigillum stand-in: answers verified when `ok`, and records the asks.
    struct FakeSigillum {
        ok: bool,
        asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl crate::sigillum::KeyCheck for FakeSigillum {
        fn verify(&self, user: &str) -> Result<(), String> {
            self.asked.lock().unwrap().push(format!("verify {user}"));
            if self.ok { Ok(()) } else { Err("not verified (NotAllowed)".into()) }
        }
        fn enrol(&self, user: &str, name: &str) -> Result<(), String> {
            self.asked.lock().unwrap().push(format!("enrol {user} {name}"));
            if self.ok { Ok(()) } else { Err("not verified (NotAllowed)".into()) }
        }
    }

    #[test]
    fn control_unlock_with_a_key_and_enrol() {
        use crate::control::{handle, Request, Response};
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let path = seat_file("key");
        let mut o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(path.clone())
            .with_sigillum(Box::new(FakeSigillum { ok: true, asked: asked.clone() }));
        assert!(matches!(handle(&mut o, Request::UnlockWithKey), Response::Err { .. }), "no session");
        handle(&mut o, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        assert!(matches!(handle(&mut o, Request::UnlockWithKey), Response::Err { .. }), "not locked: no sheet");
        // Settings adds a key in the unlocked session.
        assert_eq!(handle(&mut o, Request::EnrolKey { name: "YubiKey".into() }), Response::Ok { active: Some("alice".into()) });
        handle(&mut o, Request::Lock);
        assert!(matches!(handle(&mut o, Request::EnrolKey { name: "x".into() }), Response::Err { .. }), "no enrolling while locked");
        assert_eq!(handle(&mut o, Request::UnlockWithKey), Response::Ok { active: Some("alice".into()) });
        assert!(!seat::is_locked_at(&path));
        assert_eq!(*asked.lock().unwrap(), vec!["enrol alice YubiKey", "verify alice"]);
    }

    #[test]
    fn a_refused_key_leaves_the_screen_locked() {
        use crate::control::{handle, Request, Response};
        let path = seat_file("keyno");
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(path.clone())
            .with_sigillum(Box::new(FakeSigillum { ok: false, asked }));
        handle(&mut o, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        handle(&mut o, Request::Lock);
        assert!(matches!(handle(&mut o, Request::UnlockWithKey), Response::Err { .. }));
        assert!(seat::is_locked_at(&path), "still locked");
        // Without Sigillum configured there is no key unlock at all.
        let mut bare = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("keybare"));
        handle(&mut bare, Request::Login { user: "bob".into(), password: "pw".into(), frontend: Frontend::Gui });
        handle(&mut bare, Request::Lock);
        assert!(matches!(handle(&mut bare, Request::UnlockWithKey), Response::Err { .. }));
    }

    #[test]
    fn control_handle_rejects_bad_credentials() {
        use crate::control::{handle, Request, Response};
        let mut o = Ostiarius::new(MockLauncher::default()).with_seat_path(seat_file("ctlbad"));
        let bad = Request::Login { user: "alice".into(), password: "".into(), frontend: Frontend::Gui };
        assert!(matches!(handle(&mut o, bad), Response::Err { .. }));
        assert!(o.active_human().is_none(), "no session on failed auth");
    }

    #[test]
    fn control_request_round_trips_as_json() {
        use crate::control::Request;
        let r = Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Cli };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains("\"op\":\"login\"") && s.contains("\"frontend\":\"cli\""));
        let back: Request = serde_json::from_str(&s).unwrap();
        assert!(matches!(back, Request::Login { frontend: Frontend::Cli, .. }));
    }

    #[test]
    fn oobe_create_with_recovery_and_recover_with_code_derive_identical_key() {
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!("ost-oobe-arca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("arcad.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        #[derive(Default)]
        struct Recorded {
            created_recovery: Option<[u8; 32]>,
            recovered_key: Option<[u8; 32]>,
            v_create_calls: usize,
            v_recover_calls: usize,
        }

        let rec = Arc::new(Mutex::new(Recorded::default()));
        let rec_srv = rec.clone();

        // Minimal mock arcad speaking the real arcad::proto framing for V_KDF, V_CREATE, V_RECOVER.
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut rd = stream.try_clone().unwrap();
                let mut wr = stream;
                while let Ok(Some(frame)) = arcad::proto::read_frame(&mut rd) {
                    let b = frame.as_ref();
                    if b.len() < 2 {
                        break;
                    }
                    let opcode = u16::from_le_bytes([b[0], b[1]]);
                    let body = &b[2..];
                    match opcode {
                        arcad::proto::op::V_KDF => {
                            // salt[16] | m_kib=64 | t_cost=1 | p_cost=1 (fast test Argon2id)
                            let mut reply = Vec::with_capacity(28);
                            reply.extend_from_slice(&[0x33u8; 16]);
                            reply.extend_from_slice(&64u32.to_le_bytes());
                            reply.extend_from_slice(&1u32.to_le_bytes());
                            reply.extend_from_slice(&1u32.to_le_bytes());
                            arcad::proto::write_reply(&mut wr, arcad::proto::status::OK, &reply).unwrap();
                        }
                        arcad::proto::op::V_CREATE => {
                            // str user (u32 LE len + bytes) | root[32] | recovery[32]
                            let ulen = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
                            let user = std::str::from_utf8(&body[4..4 + ulen]).unwrap();
                            assert_eq!(user, "alice");
                            let rest = &body[4 + ulen..];
                            assert_eq!(rest.len(), 64, "V_CREATE must include root[32] + recovery[32]");
                            let mut rk = [0u8; 32];
                            rk.copy_from_slice(&rest[32..64]);
                            let mut g = rec_srv.lock().unwrap();
                            g.created_recovery = Some(rk);
                            g.v_create_calls += 1;
                            arcad::proto::write_reply(&mut wr, arcad::proto::status::OK, &[]).unwrap();
                        }
                        arcad::proto::op::V_RECOVER => {
                            // str user (u32 LE len + bytes) | recovery[32] | new_a[32]
                            let ulen = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
                            let user = std::str::from_utf8(&body[4..4 + ulen]).unwrap();
                            assert_eq!(user, "alice");
                            let rest = &body[4 + ulen..];
                            assert_eq!(rest.len(), 64, "V_RECOVER must include recovery[32] + new_a[32]");
                            let mut rk = [0u8; 32];
                            rk.copy_from_slice(&rest[0..32]);
                            let mut g = rec_srv.lock().unwrap();
                            g.recovered_key = Some(rk);
                            g.v_recover_calls += 1;
                            arcad::proto::write_reply(&mut wr, arcad::proto::status::OK, &[]).unwrap();
                        }
                        other => panic!("unexpected opcode {other:#x}"),
                    }
                }
                if rec_srv.lock().unwrap().v_recover_calls >= 1 {
                    break;
                }
            }
        });

        let o = Ostiarius::new(MockLauncher::default()).with_arca(&sock);

        // Fail-closed checks without contacting arcad.
        assert!(o.create_with_recovery("", "pw").is_err());
        assert!(o.create_with_recovery("alice", "").is_err());
        assert!(o.recover_with_code("alice", "NOT-A-VALID-CODE", "newpw").is_err());
        assert_eq!(rec.lock().unwrap().v_create_calls, 0);
        assert_eq!(rec.lock().unwrap().v_recover_calls, 0);

        // First-boot V_CREATE returns formatted 6x5 Crockford code.
        let code = o.create_with_recovery("alice", "initial-pass").unwrap();
        assert_eq!(code.as_str().len(), recovery::RECOVERY_CODE_LEN);
        let expected_key = recovery::derive_recovery_key_from_code(code.as_str()).unwrap();
        assert_eq!(rec.lock().unwrap().created_recovery, Some(*expected_key.as_bytes()));

        // Committing an explicit code via create_with_recovery_code derives the identical key.
        o.create_with_recovery_code("alice", "initial-pass", code.as_str()).unwrap();
        assert_eq!(rec.lock().unwrap().created_recovery, Some(*expected_key.as_bytes()));
        assert!(o.create_with_recovery_code("alice", "initial-pass", "BAD-CODE").is_err());

        // V_RECOVER with user-typed lowercase/spaced/O-L-substituted code derives exact same recovery[32].
        let user_typed = code
            .as_str()
            .to_lowercase()
            .replace('-', " ")
            .replace('0', "o")
            .replace('1', "l");
        o.recover_with_code("alice", &user_typed, "rotated-pass").unwrap();

        server.join().unwrap();
        let g = rec.lock().unwrap();
        assert_eq!(g.v_create_calls, 2);
        assert_eq!(g.v_recover_calls, 1);
        assert_eq!(
            g.created_recovery, g.recovered_key,
            "V_CREATE and V_RECOVER must derive byte-for-byte identical recovery[32]"
        );

        // Without Arca configured, both OOBE helpers fail closed.
        let bare = Ostiarius::new(MockLauncher::default());
        assert!(bare.create_with_recovery("alice", "pw").is_err());
        assert!(bare.recover_with_code("alice", code.as_str(), "newpw").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ostiarius_gpu_trial_confirm_and_revert_helpers() {
        let dir = std::env::temp_dir().join(format!("ost-gpu-helper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gpu-trial.state");

        let o = Ostiarius::new(MockLauncher::default()).with_gpu_trial_path(&path);
        o.gpu_trial_latch().arm_trial("atrium_gpu_amd").unwrap();
        assert_eq!(
            o.gpu_trial_latch().decide_gpu_boot(),
            gpu_trial::GpuBootDecision::LoadTrial {
                driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(
            o.confirm_gpu_trial().unwrap(),
            gpu_trial::GpuTrialState::Confirmed {
                driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(
            o.revert_gpu_trial("user opted back to safe graphics").unwrap(),
            gpu_trial::GpuTrialState::Reverted {
                driver: "atrium_gpu_amd".into(),
                reason: "user opted back to safe graphics".into(),
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct MockPowerActuator {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        backlight: u8,
        fail_suspend: bool,
    }

    impl crate::power::PowerActuator for MockPowerActuator {
        fn set_power_policy(&mut self, policy: u8) -> Result<(), String> {
            self.events.lock().unwrap().push(format!("policy:{policy}"));
            Ok(())
        }
        fn set_energy_cap_mw(&mut self, cap_mw: u64) -> Result<(), String> {
            self.events.lock().unwrap().push(format!("cap:{cap_mw}"));
            Ok(())
        }
        fn set_backlight(&mut self, percent: u8) -> Result<(), String> {
            self.backlight = percent;
            self.events.lock().unwrap().push(format!("backlight:{percent}"));
            Ok(())
        }
        fn get_backlight(&self) -> Result<u8, String> {
            Ok(self.backlight)
        }
        fn suspend(&mut self) -> Result<(), String> {
            if self.fail_suspend {
                return Err("suspend failed".into());
            }
            self.events.lock().unwrap().push("suspend".into());
            Ok(())
        }
        fn reboot(&mut self) -> Result<(), String> {
            self.events.lock().unwrap().push("reboot".into());
            Ok(())
        }
        fn shutdown(&mut self) -> Result<(), String> {
            self.events.lock().unwrap().push("shutdown".into());
            Ok(())
        }
    }

    #[test]
    fn suspend_locks_active_session_before_suspending() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("suspend-d2");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(path.clone())
            .with_power_actuator(Box::new(MockPowerActuator {
                events: events.clone(),
                backlight: 80,
                fail_suspend: false,
            }));

        handle_as(
            &mut o,
            Access::Full,
            Request::Login {
                user: "alice".into(),
                password: "pw".into(),
                frontend: Frontend::Gui,
            },
        );
        assert!(!seat::is_locked_at(&path));

        let resp = handle_as(&mut o, Access::Power, Request::Suspend);
        assert_eq!(resp, Response::Ok { active: Some("alice".into()) });
        assert!(seat::is_locked_at(&path), "D2: active session must be locked before suspend");
        assert!(
            o.launcher
                .launched
                .iter()
                .any(|s| s.app_id == "org.atrium.vestibulum" && s.for_person.as_deref() == Some("alice")),
            "D2: lock screen launched before suspend"
        );
        assert_eq!(*events.lock().unwrap(), vec!["suspend".to_string()]);
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[test]
    fn suspend_refuses_when_lock_screen_fails() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("suspend-lockfail");
        seat::set_active_at(&path, "alice").unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(FailLauncher)
            .with_seat_path(path.clone())
            .with_power_actuator(Box::new(MockPowerActuator {
                events: events.clone(),
                backlight: 80,
                fail_suspend: false,
            }));

        let resp = handle_as(&mut o, Access::Power, Request::Suspend);
        assert!(matches!(resp, Response::Err { .. }), "expected Err, got {resp:?}");
        assert!(events.lock().unwrap().is_empty(), "must refuse suspend if locking fails");
        assert!(!seat::is_locked_at(&path));
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[test]
    fn suspend_without_active_session_proceeds_without_locking() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("suspend-nosess");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(path.clone())
            .with_power_actuator(Box::new(MockPowerActuator {
                events: events.clone(),
                backlight: 80,
                fail_suspend: false,
            }));

        let resp = handle_as(&mut o, Access::Power, Request::Suspend);
        assert_eq!(resp, Response::Ok { active: None });
        assert!(!seat::is_locked_at(&path));
        assert_eq!(*events.lock().unwrap(), vec!["suspend".to_string()]);
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[test]
    fn power_access_allows_power_and_lock_but_denies_auth_and_session() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("power-access");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(path.clone())
            .with_power_actuator(Box::new(MockPowerActuator {
                events: events.clone(),
                backlight: 80,
                fail_suspend: false,
            }));

        for denied in [
            Request::Login {
                user: "alice".into(),
                password: "pw".into(),
                frontend: Frontend::Gui,
            },
            Request::Logout,
            Request::Unlock { password: "pw".into() },
            Request::UnlockWithKey,
            Request::EnrolKey { name: "k".into() },
        ] {
            assert!(
                matches!(handle_as(&mut o, Access::Power, denied), Response::Err { .. }),
                "Access::Power must deny session/auth requests"
            );
        }

        assert_eq!(handle_as(&mut o, Access::Power, Request::SetPowerPolicy { policy: 3 }), Response::Ok { active: None });
        assert_eq!(handle_as(&mut o, Access::Power, Request::SetEnergyCapMw { cap_mw: 15_000 }), Response::Ok { active: None });
        assert_eq!(handle_as(&mut o, Access::Power, Request::SetBacklight { percent: 45 }), Response::Ok { active: None });
        assert_eq!(handle_as(&mut o, Access::Power, Request::Reboot), Response::Ok { active: None });
        assert_eq!(handle_as(&mut o, Access::Power, Request::Shutdown), Response::Ok { active: None });
        assert_eq!(
            *events.lock().unwrap(),
            vec!["policy:3", "cap:15000", "backlight:45", "reboot", "shutdown"]
        );

        // LockOnly must still deny all power ops.
        for r in [
            Request::Suspend,
            Request::Reboot,
            Request::Shutdown,
            Request::SetPowerPolicy { policy: 0 },
            Request::SetEnergyCapMw { cap_mw: 0 },
            Request::SetBacklight { percent: 50 },
        ] {
            assert!(matches!(handle_as(&mut o, Access::Own, r), Response::Err { .. }));
        }
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[test]
    fn power_actuation_rejects_out_of_range_values() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("power-bounds");
        let mut o = Ostiarius::new(MockLauncher::default())
            .with_seat_path(path.clone())
            .with_power_actuator(Box::new(MockPowerActuator::default()));
        assert!(matches!(handle_as(&mut o, Access::Power, Request::SetPowerPolicy { policy: 11 }), Response::Err { .. }));
        assert!(matches!(handle_as(&mut o, Access::Power, Request::SetBacklight { percent: 101 }), Response::Err { .. }));
        assert!(matches!(handle_as(&mut o, Access::Power, Request::SetEnergyCapMw { cap_mw: crate::power::MAX_ENERGY_CAP_MW + 1 }), Response::Err { .. }));
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[derive(Default)]
    struct MockVault {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail_lock_persona: bool,
    }

    impl crate::SecretVault for MockVault {
        fn verify(&self, user: &str, passcode: &[u8]) -> Result<Option<bool>, arcad::client::ClientError> {
            use arcad::client::ClientError;
            match user {
                "carol" => Ok(Some(passcode == b"stored")),
                "locked" => Err(ClientError::Refused(arcad::proto::status::TPM_LOCKOUT)),
                "guessed" => Err(ClientError::TooManyGuesses(std::time::Duration::from_secs(61))),
                "broken" => Err(ClientError::Refused(arcad::proto::status::INTERNAL)),
                "cut off" => Err(ClientError::Io(std::io::ErrorKind::PermissionDenied.into())),
                "unreachable" => Err(ClientError::Io(std::io::ErrorKind::NotFound.into())),
                _ => Ok(None),
            }
        }
        fn unlock(&self, _user: &str, _passcode: &[u8]) -> Result<arcad::client::Unlocked, arcad::client::ClientError> {
            Ok(arcad::client::Unlocked::Existing)
        }
        fn create_with_recovery(&self, _user: &str, _passcode: &[u8], _recovery_key: &[u8; 32]) -> Result<(), arcad::client::ClientError> {
            Ok(())
        }
        fn recover(&self, _user: &str, _recovery_key: &[u8; 32], _new_passcode: &[u8]) -> Result<(), arcad::client::ClientError> {
            Ok(())
        }
        fn lock(&self, user: &str) -> Result<(), arcad::client::ClientError> {
            self.events.lock().unwrap().push(format!("arca.lock:{user}"));
            Ok(())
        }
        fn lock_persona(&self, user: &str, persona: &str) -> Result<(), arcad::client::ClientError> {
            self.events.lock().unwrap().push(format!("arca.lock_persona:{user}/{persona}"));
            if self.fail_lock_persona {
                Err(arcad::client::ClientError::Refused(arcad::proto::status::INTERNAL))
            } else {
                Ok(())
            }
        }
        fn unlock_persona(&self, user: &str, persona: &str) -> Result<(), arcad::client::ClientError> {
            self.events.lock().unwrap().push(format!("arca.unlock_persona:{user}/{persona}"));
            Ok(())
        }
    }

    /// One passcode per person: the store's, where there is one.
    #[test]
    fn the_store_decides_and_pam_only_without_one() {
        let vault = MockVault::default();
        let ask = |user: &str, pw: &str| {
            let mut pam_asked = false;
            let r = crate::check_passcode(Some(&vault), user, pw, |u, p| {
                pam_asked = true;
                if p == "system" { Ok(u.to_string()) } else { Err("authentication failed".into()) }
            });
            (r.is_ok(), pam_asked)
        };
        assert_eq!(ask("carol", "stored"), (true, false));
        // Not even the right system password opens an account with a store.
        assert_eq!(ask("carol", "system"), (false, false));
        assert_eq!(ask("carol", ""), (false, false));
        assert_eq!(ask("locked", "system"), (false, false));
        assert_eq!(ask("guessed", "system"), (false, false));
        assert_eq!(ask("broken", "system"), (false, false));
        assert_eq!(ask("cut off", "system"), (false, false));
        assert_eq!(ask("bob", "system"), (true, true));
        assert_eq!(ask("bob", "stored"), (false, true));
        assert_eq!(ask("unreachable", "system"), (true, true));
        assert_eq!(ask("unreachable", "stored"), (false, true));
    }

    struct SeqLauncher {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail_persona_end: bool,
    }
    impl Launcher for SeqLauncher {
        fn launch(&mut self, s: &LaunchSpec) -> Result<Jail, String> {
            self.events.lock().unwrap().push(format!("launch:{}", s.app_id));
            Ok(Jail { name: jail_of(s), pid: 1 })
        }
        fn teardown(&mut self, app: &str) -> Result<(), String> {
            self.events.lock().unwrap().push(format!("teardown:{app}"));
            Ok(())
        }
        fn session_ended(&mut self, user: &str) -> Result<(), String> {
            self.events.lock().unwrap().push(format!("session_ended:{user}"));
            Ok(())
        }
        fn persona_ended(&mut self, user: &str, persona: &str) -> Result<(), String> {
            self.events.lock().unwrap().push(format!("persona_ended:{user}/{persona}"));
            if self.fail_persona_end {
                Err("busy overlay".into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn suspend_closes_and_locks_configured_personas_in_order_and_unlocks_on_reauth() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("suspend-persona-order");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sig_asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(SeqLauncher { events: events.clone(), fail_persona_end: false })
            .with_seat_path(path.clone())
            .with_secret_vault(Box::new(MockVault { events: events.clone(), fail_lock_persona: false }))
            .with_sigillum(Box::new(FakeSigillum { ok: true, asked: sig_asked }))
            .with_power_actuator(Box::new(MockPowerActuator {
                events: events.clone(),
                backlight: 80,
                fail_suspend: false,
            }));

        assert_eq!(
            handle_as(&mut o, Access::Full, Request::Login {
                user: "alice".into(),
                password: "pw".into(),
                frontend: Frontend::Gui,
            }),
            Response::Ok { active: Some("alice".into()) }
        );
        assert_eq!(
            handle_as(&mut o, Access::Power, Request::SetLockPersonasOnSleep {
                user: Some("alice".into()),
                personas: vec!["work".into(), "work".into(), "finance".into()],
            }),
            Response::Ok { active: Some("alice".into()) }
        );
        events.lock().unwrap().clear();

        assert_eq!(
            handle_as(&mut o, Access::Power, Request::Suspend),
            Response::Ok { active: Some("alice".into()) }
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "teardown:app-org-atrium-vestibulum",
                "launch:org.atrium.vestibulum",
                "persona_ended:alice/finance",
                "arca.lock_persona:alice/finance",
                "persona_ended:alice/work",
                "arca.lock_persona:alice/work",
                "suspend",
            ]
        );

        // Unlock with password restores both sleep-locked personas.
        events.lock().unwrap().clear();
        assert_eq!(
            handle_as(&mut o, Access::Full, Request::Unlock { password: "pw".into() }),
            Response::Ok { active: Some("alice".into()) }
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "arca.unlock_persona:alice/finance",
                "arca.unlock_persona:alice/work",
            ]
        );

        // Second cycle unlocked via Sigillum also unlocks sleep-locked personas.
        events.lock().unwrap().clear();
        assert_eq!(
            handle_as(&mut o, Access::Power, Request::Suspend),
            Response::Ok { active: Some("alice".into()) }
        );
        events.lock().unwrap().clear();
        assert_eq!(
            handle_as(&mut o, Access::Full, Request::UnlockWithKey),
            Response::Ok { active: Some("alice".into()) }
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "arca.unlock_persona:alice/finance",
                "arca.unlock_persona:alice/work",
            ]
        );
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[test]
    fn suspend_fails_closed_when_persona_close_or_lock_or_arca_missing() {
        use crate::control::{handle_as, Access, Request, Response};

        // 1. Arca not configured -> refuses before closing any persona apps or suspending.
        let path1 = seat_file("suspend-noarca");
        let events1 = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o1 = Ostiarius::new(SeqLauncher { events: events1.clone(), fail_persona_end: false })
            .with_seat_path(path1.clone())
            .with_power_actuator(Box::new(MockPowerActuator { events: events1.clone(), ..Default::default() }));
        handle_as(&mut o1, Access::Full, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        handle_as(&mut o1, Access::Power, Request::SetLockPersonasOnSleep { user: None, personas: vec!["work".into()] });
        events1.lock().unwrap().clear();
        assert!(matches!(handle_as(&mut o1, Access::Power, Request::Suspend), Response::Err { .. }));
        assert!(!events1.lock().unwrap().iter().any(|e| e.starts_with("persona_ended:") || e == "suspend"));
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path1).parent().unwrap());

        // 2. persona_ended fails -> does NOT lock in Arca or suspend.
        let path2 = seat_file("suspend-endfail");
        let events2 = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o2 = Ostiarius::new(SeqLauncher { events: events2.clone(), fail_persona_end: true })
            .with_seat_path(path2.clone())
            .with_secret_vault(Box::new(MockVault { events: events2.clone(), fail_lock_persona: false }))
            .with_power_actuator(Box::new(MockPowerActuator { events: events2.clone(), ..Default::default() }));
        handle_as(&mut o2, Access::Full, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        handle_as(&mut o2, Access::Power, Request::SetLockPersonasOnSleep { user: None, personas: vec!["work".into()] });
        events2.lock().unwrap().clear();
        assert!(matches!(handle_as(&mut o2, Access::Power, Request::Suspend), Response::Err { .. }));
        assert!(!events2.lock().unwrap().iter().any(|e| e.starts_with("arca.lock_persona") || e == "suspend"));
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path2).parent().unwrap());

        // 3. arca.lock_persona fails -> does NOT suspend.
        let path3 = seat_file("suspend-arcafail");
        let events3 = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o3 = Ostiarius::new(SeqLauncher { events: events3.clone(), fail_persona_end: false })
            .with_seat_path(path3.clone())
            .with_secret_vault(Box::new(MockVault { events: events3.clone(), fail_lock_persona: true }))
            .with_power_actuator(Box::new(MockPowerActuator { events: events3.clone(), ..Default::default() }));
        handle_as(&mut o3, Access::Full, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        handle_as(&mut o3, Access::Power, Request::SetLockPersonasOnSleep { user: None, personas: vec!["work".into()] });
        events3.lock().unwrap().clear();
        assert!(matches!(handle_as(&mut o3, Access::Power, Request::Suspend), Response::Err { .. }));
        assert!(!events3.lock().unwrap().iter().any(|e| e == "suspend"));
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path3).parent().unwrap());
    }

    #[test]
    fn set_lock_personas_on_sleep_validates_access_and_cleans_up_on_logout() {
        use crate::control::{handle_as, Access, Request, Response};
        let path = seat_file("lock-personas-val");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut o = Ostiarius::new(SeqLauncher { events: events.clone(), fail_persona_end: false })
            .with_seat_path(path.clone())
            .with_secret_vault(Box::new(MockVault { events: events.clone(), fail_lock_persona: false }))
            .with_power_actuator(Box::new(MockPowerActuator { events: events.clone(), ..Default::default() }));

        handle_as(&mut o, Access::Full, Request::Login { user: "alice".into(), password: "pw".into(), frontend: Frontend::Gui });
        handle_as(&mut o, Access::Full, Request::Login { user: "bob".into(), password: "pw".into(), frontend: Frontend::Gui });

        // LockOnly peer is denied.
        assert!(matches!(
            handle_as(&mut o, Access::Own, Request::SetLockPersonasOnSleep { user: None, personas: vec!["work".into()] }),
            Response::Err { .. }
        ));

        // Invalid persona tokens or >8 personas are rejected.
        for bad in ["personal", "portal", "Work", "../x", "1work", ""] {
            assert!(matches!(
                handle_as(&mut o, Access::Power, Request::SetLockPersonasOnSleep { user: None, personas: vec![bad.into()] }),
                Response::Err { .. }
            ));
        }
        let nine: Vec<String> = (1..=9).map(|i| format!("p{i}")).collect();
        assert!(matches!(
            handle_as(&mut o, Access::Power, Request::SetLockPersonasOnSleep { user: None, personas: nine }),
            Response::Err { .. }
        ));

        // Configure Alice while Bob is active (FUS), then log Bob out: Alice's config stays intact.
        assert_eq!(
            handle_as(&mut o, Access::Power, Request::SetLockPersonasOnSleep { user: Some("alice".into()), personas: vec!["work".into()] }),
            Response::Ok { active: Some("bob".into()) }
        );
        assert_eq!(
            handle_as(&mut o, Access::Power, Request::SetLockPersonasOnSleep { user: Some("bob".into()), personas: vec!["school".into()] }),
            Response::Ok { active: Some("bob".into()) }
        );
        assert_eq!(handle_as(&mut o, Access::Full, Request::Logout), Response::Ok { active: None });
        assert_eq!(o.lock_personas_on_sleep.get("bob"), None);
        assert_eq!(o.lock_personas_on_sleep.get("alice"), Some(&vec!["work".into()]));

        // Log Bob back in without any personas remaining locked from his previous session.
        assert_eq!(
            handle_as(&mut o, Access::Full, Request::Login { user: "bob".into(), password: "pw".into(), frontend: Frontend::Gui }),
            Response::Ok { active: Some("bob".into()) }
        );
        events.lock().unwrap().clear();
        assert_eq!(handle_as(&mut o, Access::Power, Request::Suspend), Response::Ok { active: Some("bob".into()) });
        assert_eq!(*events.lock().unwrap(), vec!["teardown:app-org-atrium-vestibulum", "launch:org.atrium.vestibulum", "suspend"]);
        let _ = std::fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }
}

#[cfg(test)]
mod w16_tests {
    use crate::gpu_trial::{valid_driver_token_bytes, valid_reason_bytes};
    use crate::recovery::decode_crockford_byte;
    use crate::verify::{lockout_duration, FIRST_LOCKOUT, MAX_LOCKOUT};

    #[test]
    fn lockout_gpu_tokens_and_crockford_guards() {
        assert_eq!(lockout_duration(0), FIRST_LOCKOUT);
        assert_eq!(lockout_duration(u32::MAX), MAX_LOCKOUT);

        assert!(!valid_driver_token_bytes(b""));
        assert!(!valid_driver_token_bytes(b"atrium-gpu"));
        assert!(valid_driver_token_bytes(b"atrium_gpu_amd"));

        assert!(!valid_reason_bytes(b"bad\"quote"));
        assert!(!valid_reason_bytes(b"bad\\slash"));
        assert!(!valid_reason_bytes(b"line\nbreak"));
        assert!(valid_reason_bytes(b"timeout waiting for confirm"));

        assert_eq!(decode_crockford_byte(b'o'), Some(0));
        assert_eq!(decode_crockford_byte(b'l'), Some(1));
        assert_eq!(decode_crockford_byte(b'u'), None);
    }
}

#[cfg(kani)]
mod verification {
    use crate::gpu_trial::{valid_driver_token_bytes, valid_reason_bytes};
    use crate::recovery::decode_crockford_byte;
    use crate::verify::{lockout_duration, FIRST_LOCKOUT, MAX_LOCKOUT};

    #[kani::proof]
    fn prove_lockout_duration_clamped_and_monotonic() {
        let a: u32 = kani::any();
        let b: u32 = kani::any();
        let da = lockout_duration(a);
        let db = lockout_duration(b);
        assert!(da >= FIRST_LOCKOUT && da <= MAX_LOCKOUT);
        assert!(db >= FIRST_LOCKOUT && db <= MAX_LOCKOUT);
        if a <= b {
            assert!(da <= db);
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_gpu_trial_driver_and_reason_bytes_block_injection() {
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let buf: [u8; 16] = kani::any();
        let slice = &buf[..len];
        if valid_driver_token_bytes(slice) {
            assert!(len > 0);
            for &c in slice {
                assert!(matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_'));
            }
        }
        if valid_reason_bytes(slice) {
            assert!(len > 0);
            for &c in slice {
                assert!(c >= 0x20 && c <= 0x7e && c != b'"' && c != b'\\');
            }
        }
    }

    #[kani::proof]
    fn prove_recovery_decode_crockford_byte_bounded() {
        let b: u8 = kani::any();
        if let Some(sym) = decode_crockford_byte(b) {
            assert!(sym < 32);
        }
        assert_eq!(decode_crockford_byte(b'O'), Some(0));
        assert_eq!(decode_crockford_byte(b'o'), Some(0));
        assert_eq!(decode_crockford_byte(b'I'), Some(1));
        assert_eq!(decode_crockford_byte(b'L'), Some(1));
        assert!(decode_crockford_byte(b'U').is_none());
        assert!(decode_crockford_byte(b'u').is_none());
    }
}
