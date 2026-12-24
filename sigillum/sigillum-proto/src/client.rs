//! Clients <-> `sigillumd` (sigillum.md §14.1), on
//! `/atrium/sockets/sigillum/sigillumd.sock`. Who the client is comes from
//! the peer uid, never from a message.

#[allow(unused_imports)]
use alloc::{boxed::Box, string::String, vec::Vec};
use serde::{Deserialize, Serialize};

pub use crate::driver::{HashAlg, SignScheme};

pub const MAX_MESSAGE: usize = 16 * 1024;
pub const SOCKET: &str = "/atrium/sockets/sigillum/sigillumd.sock";

/// Chosen by the client, unique on its connection; used to cancel.
pub type CeremonyId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Uv {
    Required,
    Preferred,
    Discouraged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Attestation {
    /// `fmt: "none"`, AAGUID zeroed (the default, §9.3).
    None,
    /// The authenticator's own statement, only after the user's yes on the
    /// sheet. Not built in S1: answered as `None`.
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Register {
    pub ceremony: CeremonyId,
    /// The site's `timeout` (WebAuthn `options.timeout`), in ms; 0 when the
    /// site gave none. sigillumd keeps it within 30 s to 10 min.
    pub timeout_ms: u32,
    pub rp_id: String,
    pub rp_name: String,
    pub client_data_hash: [u8; 32],
    pub user_id: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    pub exclude: Vec<Vec<u8>>,
    pub resident_key: bool,
    pub uv: Uv,
    pub attestation: Attestation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assert {
    pub ceremony: CeremonyId,
    /// As [`Register::timeout_ms`].
    pub timeout_ms: u32,
    pub rp_id: String,
    pub client_data_hash: [u8; 32],
    pub allow: Vec<Vec<u8>>,
    pub uv: Uv,
}

/// What a verify-each-use or step-up check is for. Only fixed purposes;
/// arcad adds the item's own description from its store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    /// arcad: use of a verify-each-use item, with the item's description.
    ArcaItem { description: String },
    /// ostiarius: unlock the lock screen.
    Unlock,
    /// A privileged system change.
    Admin,
    /// portcullisd, for Settings (personas.md §6): turning on the switch
    /// that lets `kind` (`links`, `files`, `clipboard`) cross from persona
    /// `from` to `to` (`personal` for Personal).
    Crossing { from: String, to: String, kind: String },
    /// portcullisd only (personas.md §4.1): Settings' Remove on persona
    /// `name`, which deletes that persona's app data for good.
    RemovePersona { name: String },
    /// Prelum asks before a saved printer becomes available to every persona.
    SharePrinter { printer: String },
    /// Arca signing with a verify-each-use SSH key requires an enrolled security key.
    ArcaSshSign { description: String },
    /// horreumd only (backup.md §13.7 B2-H1): restore a version of
    /// `persona`'s `folder` as of `when` into the new folder `into`
    /// (`restore`), or delete that version from the backup disk (`into`
    /// empty). `when` is horreumd's words for the version's time; `into`
    /// is the name Files gave the new folder.
    Backup { restore: bool, persona: String, folder: String, when: String, into: String },
    /// horreumd only (backup.md §15.10): put a persona restored from a
    /// backup disk back as it was, its `folders` (words, as "Documents,
    /// Pictures") from the disk `disk` (its name), as of `when`.
    BackupHome { persona: String, folders: String, disk: String, when: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Strength {
    BiometricPlain = 1,
    BiometricSecure = 2,
    KeyUv = 3,
    Passcode = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    Passcode,
    SecurityKey,
    Fingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyUser {
    pub ceremony: CeremonyId,
    pub user: String,
    pub purpose: Purpose,
    pub min_strength: Strength,
}

/// What a certificate on a token is used for (sigillum.md §10): shown on
/// the sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CertPurpose {
    /// Client authentication to this server (§10.1).
    TlsClient { host: String, port: u16 },
    /// Signing mail sent from this address (S/MIME, mail.md §10.1): only
    /// the mail apps sigillumd is told of may ask (§10.2).
    MailSign { from: String },
}

/// §10.1 step 3: the user picks a certificate from the attached tokens, for
/// a server that asked for one. Only certificates whose key can sign with
/// one of `schemes` are offered. Nothing is signed and no PIN is asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChooseCertificate {
    pub ceremony: CeremonyId,
    /// As [`Register::timeout_ms`].
    pub timeout_ms: u32,
    pub purpose: CertPurpose,
    pub schemes: Vec<SignScheme>,
}

/// §10.1 step 4: sign `digest` (the TLS `CertificateVerify` content's
/// digest) with the key of the certificate whose SHA-256 is `cert_sha256`,
/// after the user confirms on the sheet and types the token's PIN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignWithCertificate {
    pub ceremony: CeremonyId,
    pub timeout_ms: u32,
    pub purpose: CertPurpose,
    pub cert_sha256: [u8; 32],
    pub scheme: SignScheme,
    pub digest: Vec<u8>,
}

/// ostiarius: add a security key the user can verify with (sigillum.md §12):
/// the passcode first, then the key registers with UV (its PIN) for
/// [`VERIFY_RP`]. The key is then offered on that user's verify sheets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolKey {
    pub ceremony: CeremonyId,
    pub user: String,
    /// The user's name for the key ("Blue YubiKey"), shown when it's listed.
    pub name: String,
}

/// Summary of one enrolled login security key returned by [`ListKeys`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeySummary {
    pub cred_id: Vec<u8>,
    pub name: String,
    pub sign_count: u32,
}

/// ostiarius or Curia Settings: list a user's enrolled login security keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListKeys {
    pub ceremony: CeremonyId,
    pub user: String,
}

/// ostiarius or Curia Settings: remove an enrolled login security key (confirmed
/// with the user's passcode on Sigillum's trusted sheet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveKey {
    pub ceremony: CeremonyId,
    pub user: String,
    pub cred_id: Vec<u8>,
}

/// The RP ID local verification uses: not a domain, so no website's RP ID
/// (`valid_domain`) or app's private one (`app:...`) can equal it.
pub const VERIFY_RP: &str = "atrium:sigillum/verify";

/// Most security keys one user enrols.
pub const MAX_LOGIN_KEYS: usize = 8;

/// Most schemes a [`ChooseCertificate`] names.
pub const MAX_SCHEMES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Register(Register),
    Assert(Assert),
    VerifyUser(VerifyUser),
    ChooseCertificate(ChooseCertificate),
    SignWithCertificate(SignWithCertificate),
    EnrolKey(EnrolKey),
    ListKeys(ListKeys),
    RemoveKey(RemoveKey),
    Cancel { ceremony: CeremonyId },
}

impl Request {
    pub fn ceremony(&self) -> CeremonyId {
        match self {
            Request::Register(r) => r.ceremony,
            Request::Assert(a) => a.ceremony,
            Request::VerifyUser(v) => v.ceremony,
            Request::ChooseCertificate(c) => c.ceremony,
            Request::SignWithCertificate(s) => s.ceremony,
            Request::EnrolKey(e) => e.ceremony,
            Request::ListKeys(l) => l.ceremony,
            Request::RemoveKey(r) => r.ceremony,
            Request::Cancel { ceremony } => *ceremony,
        }
    }
}

/// Which kind of authenticator answered (for the RP's `authenticatorAttachment`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthenticatorClass {
    /// Arca's platform authenticator.
    Platform,
    /// A roaming key over USB.
    Usb,
    Ble,
    Nfc,
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// Not something this client may ask.
    Denied,
    /// The user cancelled, the ceremony timed out, or an authenticator
    /// refused. The page gets `NotAllowedError` (§9.4).
    NotAllowed,
    /// `create` with a credential the authenticator already holds.
    Excluded,
    UnknownPeer,
    Busy,
    Malformed,
    /// The user's session isn't unlocked.
    Locked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Registered {
        ceremony: CeremonyId,
        cred_id: Vec<u8>,
        auth_data: Vec<u8>,
        att_obj: Vec<u8>,
        authenticator: AuthenticatorClass,
    },
    Asserted {
        ceremony: CeremonyId,
        cred_id: Vec<u8>,
        auth_data: Vec<u8>,
        signature: Vec<u8>,
        user_handle: Option<Vec<u8>>,
        authenticator: AuthenticatorClass,
    },
    Verified {
        ceremony: CeremonyId,
        method: Method,
        strength: Strength,
    },
    /// The certificate the user picked (DER), as the token holds it.
    CertificateChosen {
        ceremony: CeremonyId,
        cert: Vec<u8>,
    },
    /// The token's signature, checked by sigillumd against the
    /// certificate's key. ECDSA is `r || s`.
    CertificateSigned {
        ceremony: CeremonyId,
        signature: Vec<u8>,
    },
    /// The key is enrolled for the user.
    KeyEnrolled {
        ceremony: CeremonyId,
    },
    /// The user's enrolled login security keys.
    Keys {
        ceremony: CeremonyId,
        keys: Vec<KeySummary>,
    },
    /// The enrolled login security key was removed.
    KeyRemoved {
        ceremony: CeremonyId,
    },
    Refused {
        ceremony: CeremonyId,
        reason: Refusal,
    },
}
