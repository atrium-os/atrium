//! What Arca holds (arca.md §2, §3, §6.2).

use crate::codec::{Reader, Writer};
use crate::Error;

/// Caps on every variable field, so no record can be made to allocate much.
pub mod caps {
    pub const PERSONA: usize = 64;
    pub const USER: usize = 64;
    pub const HOST: usize = 253;
    pub const APP_ID: usize = 255;
    pub const RP_ID: usize = 253;
    pub const ACCOUNT: usize = 512;
    pub const SCOPE: usize = 4096;
    /// A cookie is at most 4 KiB on the web; passkeys and SSH keys are small.
    /// Larger secrets (a certificate chain) are not Arca's business.
    pub const VALUE: usize = 16 * 1024;
    /// Items per recipient group (cookie count limits per origin are tighter
    /// and enforced by the web profile, A2).
    pub const ITEMS_PER_GROUP: usize = 1024;
}

/// When an item is usable (arca.md §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Class {
    /// From the first unlock after boot until shutdown, including while
    /// the screen is locked. Cookies, tokens, push keys.
    AfterFirstUnlock = 1,
    /// Only while the session is unlocked; the key is evicted at lock.
    /// Passwords, refresh tokens, API keys.
    WhileUnlocked = 2,
    /// Each use passes a Vestibulum check.
    VerifyEachUse = 3,
}

impl Class {
    pub const ALL: [Class; 3] = [Class::AfterFirstUnlock, Class::WhileUnlocked, Class::VerifyEachUse];
    pub fn from_u8(v: u8) -> Result<Class, Error> {
        match v {
            1 => Ok(Class::AfterFirstUnlock),
            2 => Ok(Class::WhileUnlocked),
            3 => Ok(Class::VerifyEachUse),
            _ => Err(Error::Corrupt("unknown class")),
        }
    }
}

/// Key or bearer (arca.md §2). The shape decides how an item may be handed
/// over: a key is never released, only used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Shape {
    Key = 1,
    Bearer = 2,
}

/// What an item is. The shape follows from the kind, so an item can't be a
/// "key" that the daemon then releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Kind {
    Password = 1,
    Cookie = 2,
    OAuthToken = 3,
    ApiKey = 4,
    HttpAuth = 5,
    Totp = 6,
    /// A Bluetooth bond key (link key, LTK, IRK): a machine-store item that
    /// its service hands to the controller (bluetooth.md §9).
    BluetoothKey = 7,
    /// A Wi-Fi network credential (WPA passphrase or PSK): a machine-store
    /// item that `aura-keys` turns into a PMK for one join (wifi.md §3.4).
    WifiCredential = 8,
    /// A WireGuard preshared key (vpn.md §4.3): 32 bytes, released to the
    /// tunnel's engine through cryptad when it starts.
    WireGuardPsk = 9,
    /// A saved secure-release PIN scoped to a printer and persona.
    PrintPin = 10,
    /// An ed25519 signing key (per-service keypairs, insula.md §13.3).
    Ed25519 = 0x100,
    /// A P-256 key (passkeys, ES256).
    P256 = 0x101,
    /// A symmetric key released only as an unwrap/derive operation
    /// (the Loculus master key).
    Symmetric = 0x102,
    /// A Tessera volume or key-group key (tessera-encryption.md §4.1):
    /// loaded into the kernel keyring by arcad and never given to any
    /// process. Scope `key_id[16] | volume uuid[16] | group u64 LE`; value
    /// `key[32] | high_water u64 LE`; account is the label.
    VolumeKey = 0x103,
    /// A WireGuard static key (X25519, vpn.md §4.3): used only through
    /// `DH_X25519`, never released. Value: the 32-byte private scalar.
    WireGuardKey = 0x104,
    /// A TLS client key for a VPN gateway (P-256, vpn.md §9.3): used only
    /// through `SIGN` by the crypta service, never released. Value: the
    /// 32-byte scalar.
    TlsClientKey = 0x105,
    /// RSA key for Mail's CMS content-key transport.
    SmimeRsaKey = 0x106,
    /// Dedicated legacy receive-only RSA key.
    SmimeLegacyRsaKey = 0x107,
    /// Device-bound session credential (DBSC) P-256 signing key (`tpm-boot.md` §4.5).
    DbscKey = 0x108,
    /// Device-bound WebAuthn passkey (P-256, non-exportable, TPM-resident when TPM present).
    DeviceBoundP256 = 0x109,
    /// Tessera FDE master key (`FDE_MK`, 32 bytes, `tessera-fde.md`): held in the
    /// machine store only, used solely by privileged FDE slot/HWM mutations, never released.
    FdeMasterKey = 0x10A,
}

impl Kind {
    pub fn from_u16(v: u16) -> Result<Kind, Error> {
        use Kind::*;
        Ok(match v {
            1 => Password,
            2 => Cookie,
            3 => OAuthToken,
            4 => ApiKey,
            5 => HttpAuth,
            6 => Totp,
            7 => BluetoothKey,
            8 => WifiCredential,
            9 => WireGuardPsk,
            10 => PrintPin,
            0x100 => Ed25519,
            0x101 => P256,
            0x102 => Symmetric,
            0x103 => VolumeKey,
            0x104 => WireGuardKey,
            0x105 => TlsClientKey,
            0x106 => SmimeRsaKey,
            0x107 => SmimeLegacyRsaKey,
            0x108 => DbscKey,
            0x109 => DeviceBoundP256,
            0x10A => FdeMasterKey,
            _ => return Err(Error::Corrupt("unknown kind")),
        })
    }
    pub fn shape(self) -> Shape {
        if (self as u16) >= 0x100 { Shape::Key } else { Shape::Bearer }
    }
}

/// Who created an item (arca.md §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Provenance {
    UserTyped = 1,
    ServerSet = 2,
    AppMinted = 3,
    ArcaGenerated = 4,
    Migrated = 5,
}

impl Provenance {
    pub fn from_u8(v: u8) -> Result<Provenance, Error> {
        use Provenance::*;
        Ok(match v {
            1 => UserTyped,
            2 => ServerSet,
            3 => AppMinted,
            4 => ArcaGenerated,
            5 => Migrated,
            _ => return Err(Error::Corrupt("unknown provenance")),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Scheme {
    Https = 1,
    /// Allowed as a recipient only for items created from `http`; an item
    /// bound to `https` is never sent over `http` because the schemes are
    /// different recipients.
    Http = 2,
    /// IMAP over implicit TLS (RFC 8314), logged in by a mail courier
    /// (mail.md §5.2). Mail schemes never carry a partition.
    Imaps = 3,
    /// SMTP submission over implicit TLS (RFC 8314).
    Submissions = 4,
    /// IMAP on a plain port, upgraded with STARTTLS before anything is
    /// sent; the courier refuses to continue without TLS.
    Imap = 5,
    /// SMTP submission on port 587, upgraded with STARTTLS likewise.
    Submission = 6,
    /// ManageSieve (RFC 5804, port 4190): the server's filters and
    /// automatic reply, always upgraded with STARTTLS (mail.md §11.6).
    Sieve = 7,
}

impl Scheme {
    pub fn from_u8(v: u8) -> Option<Scheme> {
        Some(match v {
            1 => Scheme::Https,
            2 => Scheme::Http,
            3 => Scheme::Imaps,
            4 => Scheme::Submissions,
            5 => Scheme::Imap,
            6 => Scheme::Submission,
            7 => Scheme::Sieve,
            _ => return None,
        })
    }

    /// The name in labels and logs (`imaps://host:993`).
    pub fn name(self) -> &'static str {
        match self {
            Scheme::Https => "https",
            Scheme::Http => "http",
            Scheme::Imaps => "imaps",
            Scheme::Submissions => "submissions",
            Scheme::Imap => "imap",
            Scheme::Submission => "submission",
            Scheme::Sieve => "sieve",
        }
    }

    pub fn from_name(n: &str) -> Option<Scheme> {
        [Scheme::Https, Scheme::Http, Scheme::Imaps, Scheme::Submissions, Scheme::Imap, Scheme::Submission, Scheme::Sieve]
            .into_iter()
            .find(|s| s.name() == n)
    }

    /// A mail protocol, logged in by a mail courier rather than carrying
    /// HTTP requests.
    pub fn is_mail(self) -> bool {
        matches!(self, Scheme::Imaps | Scheme::Submissions | Scheme::Imap | Scheme::Submission | Scheme::Sieve)
    }

    /// ManageSieve.
    pub fn is_sieve(self) -> bool {
        self == Scheme::Sieve
    }

    /// IMAP (as opposed to SMTP submission).
    pub fn is_imap(self) -> bool {
        matches!(self, Scheme::Imaps | Scheme::Imap)
    }

    /// TLS from the first byte (as opposed to STARTTLS).
    pub fn implicit_tls(self) -> bool {
        !matches!(self, Scheme::Imap | Scheme::Submission | Scheme::Http | Scheme::Sieve)
    }
}

/// The one party that may receive an item or its effect (arca.md §3).
/// Arca matches recipients by exact equality of this value, and refuses
/// non-canonical spellings at construction so that there is exactly one
/// encoding per recipient.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Recipient {
    /// A network endpoint, verified by the courier's own TLS handshake.
    /// `partition` is the top-level site for web items (§8.2), or None.
    Endpoint { scheme: Scheme, host: String, port: u16, partition: Option<String> },
    /// An app, verified by its channel: publisher key + app id.
    App { publisher: [u8; 32], app_id: String },
    /// The user's own eyes, after a Vestibulum check.
    User,
    /// A WebAuthn relying party ID: the key is used, never released.
    RpId(String),
    /// An Atrium system service, verified by its fixed uid (arcad's
    /// configuration): `vinculumd` for Bluetooth bonds. Machine store only.
    Service(String),
    /// A network share (network-shares.md §5.1): the server at host:port,
    /// the folder, and the identity it proved, for SFTP the SHA-256 of its
    /// SSH host key blob. Only the share server registered for exactly this
    /// share, after its handshake proved that key, gets the item.
    Share { proto: ShareProto, host: String, port: u16, path: String, key: [u8; 32] },
    /// A saved IPPS printer, identified by its TLS key and IPP UUID.
    Printer { key: [u8; 32], uuid: String },
    /// The signed Mail publisher, through the persona-bound CMS operation.
    Smime { publisher: [u8; 32] },
    /// A separate recipient for the legacy receive-only operation.
    SmimeLegacy { publisher: [u8; 32] },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum ShareProto {
    Sftp = 1,
    /// WebDAV over HTTPS (S2). The key is the SHA-256 of the server's
    /// public key (SPKI) for a pinned, self-signed server, or all zeros
    /// for one whose certificate the trust store vouches for by name.
    Webdav = 2,
    /// SMB 3.1.1 with a password (S3). The key is a digest of the server's
    /// GUID: a hint that the same machine answers, not proof (§5.3).
    Smb = 3,
}

impl ShareProto {
    pub fn from_u8(b: u8) -> Option<ShareProto> {
        match b {
            1 => Some(ShareProto::Sftp),
            2 => Some(ShareProto::Webdav),
            3 => Some(ShareProto::Smb),
            _ => None,
        }
    }

    /// As registry lines and logs write it.
    pub fn name(self) -> &'static str {
        match self {
            ShareProto::Sftp => "sftp",
            ShareProto::Webdav => "webdav",
            ShareProto::Smb => "smb",
        }
    }

    pub fn from_name(s: &str) -> Option<ShareProto> {
        match s {
            "sftp" => Some(ShareProto::Sftp),
            "webdav" => Some(ShareProto::Webdav),
            "smb" => Some(ShareProto::Smb),
            _ => None,
        }
    }
}

/// A share's host: a lowercase DNS name or an address literal (dotted IPv4,
/// or IPv6 without brackets, lowercase). An SSH share's identity is its host
/// key, not its name, so literals are fine here.
fn valid_share_host(h: &str) -> bool {
    if valid_host(h) {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return ip.to_string() == h;
    }
    false
}

/// A share's folder on the server: printable, at most 1024 bytes.
fn valid_share_path(p: &str) -> bool {
    !p.is_empty() && p.len() <= 1024 && !p.chars().any(|c| c.is_control())
}

/// A service name: lowercase letters, digits, '-' and '_', at most 64.
pub fn valid_service(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

/// A lowercase ASCII DNS name (already IDNA-encoded by whoever verified
/// it), no trailing dot, no empty labels; or a bracketed IPv6 / dotted IPv4
/// literal is refused here too: Arca binds only to names TLS can verify.
fn valid_host(h: &str) -> bool {
    if h.is_empty() || h.len() > caps::HOST || h.ends_with('.') || h.starts_with('.') {
        return false;
    }
    if !h.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.') {
        return false;
    }
    if h.split('.').any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-')) {
        return false;
    }
    // An all-numeric last label is an IPv4 literal, not a name.
    !h.rsplit('.').next().unwrap().bytes().all(|c| c.is_ascii_digit())
}

fn valid_app_id(a: &str) -> bool {
    !a.is_empty()
        && a.len() <= caps::APP_ID
        && a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-' || c == b'_')
}

impl Recipient {
    pub fn endpoint(scheme: Scheme, host: &str, port: u16, partition: Option<&str>) -> Result<Recipient, Error> {
        if !valid_host(host) || port == 0 {
            return Err(Error::BadRecipient);
        }
        if scheme.is_mail() && partition.is_some() {
            return Err(Error::BadRecipient);
        }
        if let Some(p) = partition {
            if !valid_host(p) {
                return Err(Error::BadRecipient);
            }
        }
        Ok(Recipient::Endpoint { scheme, host: host.into(), port, partition: partition.map(Into::into) })
    }

    pub fn app(publisher: [u8; 32], app_id: &str) -> Result<Recipient, Error> {
        if !valid_app_id(app_id) {
            return Err(Error::BadRecipient);
        }
        Ok(Recipient::App { publisher, app_id: app_id.into() })
    }

    pub fn share(proto: ShareProto, host: &str, port: u16, path: &str, key: [u8; 32]) -> Result<Recipient, Error> {
        if !valid_share_host(host) || port == 0 || !valid_share_path(path) {
            return Err(Error::BadRecipient);
        }
        Ok(Recipient::Share { proto, host: host.into(), port, path: path.into(), key })
    }

    pub fn service(name: &str) -> Result<Recipient, Error> {
        if !valid_service(name) {
            return Err(Error::BadRecipient);
        }
        Ok(Recipient::Service(name.into()))
    }

    pub fn rp_id(id: &str) -> Result<Recipient, Error> {
        if !valid_host(id) {
            return Err(Error::BadRecipient);
        }
        Ok(Recipient::RpId(id.into()))
    }

    /// The canonical bytes: the file encoding, and part of every AAD.
    pub fn encode(&self, w: &mut Writer) {
        match self {
            Recipient::Endpoint { scheme, host, port, partition } => {
                w.u8(1);
                w.u8(*scheme as u8);
                w.str(host);
                w.u16(*port);
                match partition {
                    None => w.u8(0),
                    Some(p) => {
                        w.u8(1);
                        w.str(p);
                    }
                }
            }
            Recipient::App { publisher, app_id } => {
                w.u8(2);
                w.raw(publisher);
                w.str(app_id);
            }
            Recipient::User => w.u8(3),
            Recipient::RpId(id) => {
                w.u8(4);
                w.str(id);
            }
            Recipient::Service(n) => {
                w.u8(5);
                w.str(n);
            }
            Recipient::Share { proto, host, port, path, key } => {
                w.u8(6);
                w.u8(*proto as u8);
                w.str(host);
                w.u16(*port);
                w.str(path);
                w.raw(key);
            }
            Recipient::Printer { key, uuid } => {
                w.u8(7);
                w.raw(key);
                w.str(uuid);
            }
            Recipient::Smime { publisher } => {
                w.u8(8);
                w.raw(publisher);
            }
            Recipient::SmimeLegacy { publisher } => {
                w.u8(9);
                w.raw(publisher);
            }
        }
    }

    pub fn printer(key: [u8; 32], uuid: &str) -> Result<Self, Error> {
        if uuid.len() != 36 || !uuid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_digit() || (b'a'..=b'f').contains(&b) }
        }) {
            return Err(Error::BadRecipient);
        }
        Ok(Self::Printer { key, uuid: uuid.into() })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer::new();
        self.encode(&mut w);
        w.buf
    }

    /// Decode and re-validate: a decoded recipient obeys the same rules as
    /// a constructed one.
    pub fn decode(r: &mut Reader<'_>) -> Result<Recipient, Error> {
        match r.u8()? {
            1 => {
                let scheme = Scheme::from_u8(r.u8()?).ok_or(Error::Corrupt("scheme"))?;
                let host = r.str(caps::HOST)?.to_string();
                let port = r.u16()?;
                let partition = match r.u8()? {
                    0 => None,
                    1 => Some(r.str(caps::HOST)?.to_string()),
                    _ => return Err(Error::Corrupt("partition flag")),
                };
                Recipient::endpoint(scheme, &host, port, partition.as_deref())
                    .map_err(|_| Error::Corrupt("recipient"))
            }
            2 => {
                let publisher = r.array::<32>()?;
                let app_id = r.str(caps::APP_ID)?;
                Recipient::app(publisher, app_id).map_err(|_| Error::Corrupt("recipient"))
            }
            3 => Ok(Recipient::User),
            4 => Recipient::rp_id(r.str(caps::RP_ID)?).map_err(|_| Error::Corrupt("recipient")),
            5 => Recipient::service(r.str(64)?).map_err(|_| Error::Corrupt("recipient")),
            6 => {
                let proto = ShareProto::from_u8(r.u8()?).ok_or(Error::Corrupt("share protocol"))?;
                let host = r.str(caps::HOST)?.to_string();
                let port = r.u16()?;
                let path = r.str(1024)?.to_string();
                let key = r.array::<32>()?;
                Recipient::share(proto, &host, port, &path, key).map_err(|_| Error::Corrupt("recipient"))
            }
            7 => Recipient::printer(r.array::<32>()?, r.str(36)?).map_err(|_| Error::Corrupt("recipient")),
            8 => Ok(Recipient::Smime { publisher: r.array::<32>()? }),
            9 => Ok(Recipient::SmimeLegacy { publisher: r.array::<32>()? }),
            _ => Err(Error::Corrupt("recipient tag")),
        }
    }
}

pub fn valid_persona(p: &str) -> bool {
    !p.is_empty() && p.len() <= caps::PERSONA && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

pub fn valid_user(u: &str) -> bool {
    !u.is_empty() && u.len() <= caps::USER && u.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
}

/// 16 random bytes. Ids carry no meaning and are never derived from content.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(pub [u8; 16]);

impl ItemId {
    pub fn random() -> ItemId {
        let mut b = [0u8; 16];
        getrandom::getrandom(&mut b).expect("getrandom");
        ItemId(b)
    }
    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl std::fmt::Debug for ItemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "item/{}", self.hex())
    }
}

/// Everything about an item except its value. Safe to log apart from
/// `account`, which may be an email address: logs use the id only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemMeta {
    pub id: ItemId,
    pub version: u64,
    pub persona: String,
    pub recipient: Recipient,
    pub class: Class,
    pub kind: Kind,
    pub provenance: Provenance,
    /// The username or label; for cookies, the cookie name.
    pub account: String,
    /// Optional narrowing (methods, paths, cookie attributes), opaque to
    /// the store; interpreted by the profile that wrote it.
    pub scope: Vec<u8>,
    /// Unix seconds.
    pub created: u64,
    pub updated: u64,
    /// [`flags`] bits.
    pub flags: u32,
}

/// Item flags, kept in the sealed metadata.
pub mod flags {
    /// The user granted this app-held item's value to its app (arca.md §4.3).
    /// Set only from Arca's trusted UI, never by the app.
    pub const APP_HELD_GRANTED: u32 = 1 << 0;
    /// All defined bits; anything else in a record is corruption.
    pub const ALL: u32 = APP_HELD_GRANTED;
}

/// A new item as a client hands it in. The value is copied into locked
/// memory by the store; the caller zeroizes its own copy.
pub struct NewItem<'a> {
    pub persona: &'a str,
    pub recipient: Recipient,
    pub class: Class,
    pub kind: Kind,
    pub provenance: Provenance,
    pub account: &'a str,
    pub scope: &'a [u8],
    pub value: &'a [u8],
}
