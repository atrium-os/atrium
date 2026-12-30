//! Arca's wire (arca.md §4, §9): a fixed, length-prefixed binary schema.
//!
//! A frame is `u32 LE length | u16 LE op | body`, at most [`MAX_FRAME`]
//! bytes, read straight into locked memory (requests can carry a root key
//! or a value). A reply is `u32 LE length | u8 status | body`.
//!
//! Arca does not use Aqueduct's envelope: it has no use for content-
//! addressed uploads or a 16 MiB payload, and its receive buffers must be
//! locked. The grammar is flat: every field is a fixed-size integer, a
//! fixed array or a capped byte string, decoded with
//! [`arca_store::codec::Reader`].

use std::io::{self, Read, Write};

use arca_store::secret::LockedBuf;

/// The largest request or reply. A value is at most 16 KiB
/// (`arca_store::model::caps::VALUE`); a SIGN message at most 16 KiB.
pub const MAX_FRAME: usize = 64 * 1024;
/// The largest message SIGN accepts.
pub const MAX_SIGN_MSG: usize = 16 * 1024;
pub const SMIME_CERT_MAX: usize = 4000;
pub const SMIME_CERTS_MAX: usize = 16;

/// Opcodes. Apps use 0x01..; Vestibulum 0x40..; Arca's trusted UI 0x60..
pub mod op {
    /// Mint a key item for the calling app: `u16 kind | u8 class | str account`
    /// → `id[16] | pubkey[32]`. Kinds: `Ed25519`, `WireGuardKey`.
    pub const MINT: u16 = 0x01;
    /// `id[16]` → `pubkey[32]`.
    pub const PUBKEY: u16 = 0x02;
    /// `id[16] | bytes msg` → `sig[64]`.
    pub const SIGN: u16 = 0x03;
    /// Store a bearer secret the app was given, bound to the app itself
    /// (app-held): `u16 kind | u8 class | str account | bytes value` → `id[16]`.
    pub const STORE: u16 = 0x04;
    /// `id[16]` → `bytes value`. Only bearer items, only with a user grant.
    pub const RELEASE: u16 = 0x05;
    /// → `u32 n | n × (id[16] | u16 kind | u8 class | u32 flags | str account)`.
    pub const LIST: u16 = 0x06;
    /// `id[16]` → nothing.
    pub const DELETE: u16 = 0x07;
    /// Store a bearer secret for one endpoint, courier-attached (arca.md
    /// §4.3 class 1): `u16 kind | u8 class | str account | endpoint |
    /// bytes value` → `id[16]`. Only this app's couriers to that endpoint
    /// can use it; the app never gets it back.
    pub const STORE_FOR: u16 = 0x08;
    /// `endpoint` → as LIST, for this app's items bound to that endpoint.
    pub const LIST_FOR: u16 = 0x09;
    /// The Wi-Fi key service only (`WIFI_SERVICE`, curia.md §4):
    /// `handle[16]` → `bytes value`, once. Redeems what the user typed into
    /// a Wi-Fi passphrase field (held with `HOLD_FOR_WIFI`) and nothing
    /// else: not a stored item, not another field's value.
    pub const TAKE_WIFI: u16 = 0x0A;
    /// Keep what the user typed into (or picked on) this app's credential
    /// field as a password for one or more of this app's endpoints (mail.md
    /// §5.1: one password for the IMAP and the SMTP server), the app never
    /// holding it: `handle[16] | u8 class | str account | u8 n (1..=4) | n ×
    /// endpoint` → `n × id[16]`. The handle is redeemed once, for this app.
    pub const KEEP_FOR: u16 = 0x0B;
    /// Most endpoints one `KEEP_FOR` binds.
    pub const KEEP_FOR_MAX: usize = 4;
    /// Delete one of this app's items bound to an endpoint (what
    /// `KEEP_FOR` or a courier's `GRANTED` made; mail.md §5.1: removing an
    /// account removes its password): `endpoint | id[16]` → nothing.
    pub const DELETE_FOR: u16 = 0x0C;
    /// X25519 with one of this app's `WireGuardKey` items (vpn.md §4.3):
    /// `id[16] | point[32]` → `shared[32]`. The private key never leaves
    /// Arca; a low-order point is refused (`MALFORMED`). Also the
    /// `CRYPTA_SERVICE`'s, on its machine-store items.
    pub const DH_X25519: u16 = 0x0D;
    // The crypta service also (V4): `MINT` a `TlsClientKey` (P-256; the
    // answer's public part is the 65-byte SEC1 point), `PUBKEY` of it, and
    // `SIGN_DIGEST` with it (the Wi-Fi key service too, for 802.1X
    // EAP-TLS: wifi.md §7.4 E3, `TlsClientKey` only); `STORE` a
    // `Password` (a saved VPN password) or a `Cookie` (the gateway's
    // session, for a reconnect), `RELEASE` and `DELETE` them.
    /// The crypta service only (vpn.md §9.3): `handle[16]` → `bytes value`,
    /// once. Redeems what the person typed into a VPN sign-in field (held
    /// with `HOLD_FOR_VPN`) for the tunnel's engine, and nothing else.
    pub const TAKE_VPN: u16 = 0x0E;
    /// The crypta service only: `id[16] | digest[32]` → a DER ECDSA
    /// signature over that SHA-256 digest with one of its `TlsClientKey`
    /// items (a TLS handshake's, whose transcript can be longer than a
    /// `SIGN` message, or a certificate request's).
    pub const SIGN_DIGEST: u16 = 0x0F;
    /// The crypta service only (vpn.md §9.3): `str profile` → `u32` how
    /// many jars went. A VPN profile removed (or made anew under an old
    /// name): its sign-in window's jar (partitions `vpn-<profile>.`) goes
    /// from every unlocked person's store and from memory.
    pub const VPN_FORGET_JAR: u16 = 0x10;
    /// Print courier only. `handle[16] | user | persona | key[32] | uuid` → PIN bytes.
    pub const TAKE_PRINT_PIN: u16 = 0x11;
    /// Prelum broker: `user | persona | key[32] | uuid` → empty or one-use handle.
    pub const PRINT_LOGIN_GRANT: u16 = 0x12;
    /// Print worker: `handle[16] | key[32] | uuid` → bytes `account:password`.
    pub const TAKE_PRINT_LOGIN: u16 = 0x13;
    /// Signed Mail: empty → opaque handle[16] for the person's Navigator sheet.
    pub const MAIL_SIGN_IN: u16 = 0x14;
    /// Ticket and account address → IMAP and SMTP item ids after a successful exchange.
    pub const MAIL_SIGN_IN_RESULT: u16 = 0x15;
    /// Reauthorize existing IMAP/submission items: two ids followed by the account address.
    pub const MAIL_REAUTH: u16 = 0x16;
    pub const MAIL_SIGN_IN_CANCEL: u16 = 0x17;
    /// Signed Mail: `sha256(spki)[32] | bytes ciphertext` → a CMS content key.
    /// Fixed RSA-OAEP with SHA-256, MGF1-SHA-256, and the empty label.
    pub const MAIL_SMIME_UNWRAP: u16 = 0x18;
    /// Signed Mail: empty → `u32 count | count × bytes certificate DER`.
    pub const MAIL_SMIME_CERTS: u16 = 0x19;
    /// A trailing byte on `U_HOLD`: the field is a VPN sign-in field.
    pub const HOLD_FOR_VPN: u8 = 3;
    /// The service name in `ARCA_SERVICES` that holds WireGuard keys in the
    /// machine store (vpn.md §4.3, as built in V1): `MINT` a `WireGuardKey`,
    /// `STORE` one imported from a `.conf` (32 bytes; the only key kind
    /// ever stored rather than minted, since the file already held it),
    /// `PUBKEY` and `DH_X25519` on it. The account is the profile's name;
    /// cryptad answers each engine only for its own profile's item.
    pub const CRYPTA_SERVICE: &str = "cryptad";
    /// The service name in `ARCA_SERVICES` that may `TAKE_WIFI`.
    pub const WIFI_SERVICE: &str = "aura-keys";
    /// A trailing byte on `U_HOLD`: the field is a Wi-Fi passphrase field.
    pub const HOLD_FOR_WIFI: u8 = 1;
    /// A trailing byte on `U_HOLD`: the field is a stick recovery code's
    /// (tessera-encryption.md §7.4); only `VK_ADOPT` redeems it.
    pub const HOLD_FOR_RECOVERY: u8 = 2;

    /// `str user | root[32] [| recovery[32]]` → nothing. First login: make
    /// the user's store. On TPM-enrolled machines `recovery[32]` is required.
    pub const V_CREATE: u16 = 0x40;
    /// `str user | root[32]` → nothing.
    pub const V_UNLOCK: u16 = 0x41;
    /// `str user` → nothing.
    pub const V_LOCK: u16 = 0x42;
    /// `str user | old[32] | new[32]` → nothing.
    pub const V_REWRAP: u16 = 0x43;
    /// `str user` → `u8 state` (0 none, 1 sealed, 2 locked, 3 unlocked).
    pub const V_STATE: u16 = 0x44;
    /// `str user` → `salt[16] | u32 m_kib | u32 t_cost | u32 p_cost`: how
    /// Vestibulum derives this user's root key without a TPM. Made on first
    /// ask. Not secret, but only Vestibulum may ask (it tells who has a store).
    pub const V_KDF: u16 = 0x45;
    /// `str user | recovery[32] | new_a[32]` → nothing. Recover access using
    /// Vestibulum's recovery key and re-enroll on the current TPM (`tpm-boot.md` §4.2).
    pub const V_RECOVER: u16 = 0x46;
    /// `str user | str persona` → nothing. Rotate a persona's TPM wrapping
    /// secret (`tpm-boot.md` §4.5).
    pub const V_ROTATE_PERSONA: u16 = 0x47;
    /// `str user | str persona` → nothing. Lock one named persona in RAM
    /// (evicting its secrets, TPM persona secret, and Tessera key-group keys).
    pub const V_LOCK_PERSONA: u16 = 0x48;
    /// `str user | str persona` → nothing. Unlock one named persona (unsealing
    /// its TPM persona secret if enrolled and reloading its Tessera key-group keys).
    pub const V_UNLOCK_PERSONA: u16 = 0x49;
    /// `str user [| root[32]]` → nothing, `WRONG_ROOT` or `NO_STORE`. Is this the
    /// user's passcode? Without one: does the user have a store (asked first, since
    /// `V_KDF` leaves a file for any name)? No store is unlocked, and no persona
    /// that was locked on its own comes back. Counted as a guess, like every op
    /// that takes a passcode's key ([`crate::guess`]).
    pub const V_VERIFY: u16 = 0x4a;

    /// The user, in Arca's trusted UI, grants an app-held item to its app:
    /// `str user | publisher[32] | str app_id | id[16]` → nothing.
    pub const U_GRANT: u16 = 0x60;
    /// Revoke that grant, same body.
    pub const U_REVOKE: u16 = 0x61;

    // The credential field (arca-autofill.md). Every body starts with the
    // field's parent as arca-ui resolved it from the launch registry:
    // `str user | publisher[32] | str app_id`, the item recipient.

    /// → `u32 n | n × (id[16] | str account)`: the passwords the chip offers.
    pub const U_ACCOUNTS: u16 = 0x62;
    /// `parent | bytes value [| u8 HOLD_FOR_WIFI | HOLD_FOR_RECOVERY]` →
    /// `handle[16]`: hold what the user typed. With `HOLD_FOR_WIFI`, only
    /// the Wi-Fi key service can redeem it (`TAKE_WIFI`); with
    /// `HOLD_FOR_RECOVERY`, only `VK_ADOPT`. No courier, fill or save
    /// takes either.
    pub const U_HOLD: u16 = 0x63;
    /// `parent | id[16]` → `handle[16]`: the item the user picked on the chip.
    pub const U_HANDLE: u16 = 0x64;
    /// `parent` → `handle[16]`: a strong password made inside Arca, held
    /// pending; nobody sees it unless the user reveals it.
    pub const U_GENERATE: u16 = 0x65;
    /// `handle[16]` → nothing: the field was cleared or detached.
    pub const U_DROP: u16 = 0x66;
    /// Trusted UI only. `user | persona | key[32] | uuid | bytes PIN` → `handle[16]`.
    pub const U_HOLD_PRINT_PIN: u16 = 0x68;
    /// Trusted UI: `user | persona | key[32] | uuid | str account | bytes password`.
    pub const U_STORE_PRINT_LOGIN: u16 = 0x69;
    /// Trusted UI: printer binding followed by bytes PIN → one-use handle.
    pub const U_SAVE_PRINT_PIN: u16 = 0x6A;
    /// Trusted UI: printer binding → one-use handle for the stored PIN.
    pub const U_USE_SAVED_PRINT_PIN: u16 = 0x6B;
    /// Trusted UI: `str user | str persona (empty for Personal) | str label |
    /// bytes unencrypted PKCS#8 DER` → `sha256(spki)[32]`.
    pub const U_SMIME_IMPORT: u16 = 0x6C;
    /// Trusted UI: `str user | str persona (empty for Personal) | sha256(spki)[32]`.
    pub const U_SMIME_FORGET: u16 = 0x6D;
    /// Trusted UI: `str user | str persona (empty for Personal) | str label |
    /// bytes certificate DER | bytes unencrypted PKCS#8 DER` → `sha256(spki)[32]`.
    pub const U_SMIME_PROVISION: u16 = 0x6E;
    /// Non-default synthetic gate, trusted UI only: redeem a reserved key action.
    #[cfg(feature = "legacy-smime-integration")]
    pub const U_SMIME_SYNTHETIC_MANAGE: u16 = 0xE7;
    /// Signed synthetic Work Mail only. Read the current instance or fence
    /// one exact instance. Neither operation enrolls an account.
    pub const MAIL_FIXTURE_INSTANCE: u16 = 0xE9;
    pub const MAIL_FIXTURE_REVOKE: u16 = 0xEA;
    /// Optional lab path. Trusted UI only, fixed synthetic JMAP proof.
    #[cfg(feature = "legacy-jmap-worker")]
    pub const U_SMIME_SYNTHETIC_JMAP: u16 = 0xE8;
    /// Non-default synthetic gate, trusted UI only: reserved selection → outcome status and synthetic clean-exit marker.
    #[cfg(feature = "legacy-smime-integration")]
    pub const U_SMIME_SYNTHETIC_OPEN: u16 = 0x6F;
    /// Non-default gate, trusted UI only: uid and selection for a single
    /// subsequent open on the same connection.
    #[cfg(feature = "legacy-smime-integration")]
    pub const U_SMIME_SYNTHETIC_RESERVE: u16 = 0x67;
}

/// Web broker ops (0x70..): only the configured broker (arca.md §8.2).
pub mod broker_op {
    /// `endpoint | str partition | u8 method (the courier schema's) | str
    /// path | u8 reason (1 navigation, 2 subresource, 3 form) | str
    /// initiator host ("" = the reader's own) | u8 gesture [| str query]` →
    /// `ticket[16]`. The ticket is for exactly that method, path and query
    /// (none if omitted).
    pub const W_TICKET: u16 = 0x70;
    /// `str partition | u8 prefix` → `u32 groups`. Forget web cookie jars
    /// (arca.md §8.6, navigator-ui.md §2.4): with `prefix` 0, the jar of
    /// exactly that partition ("Forget this site" in a persona); with 1,
    /// every partition beginning with it, where it must be an Unrecorded
    /// jar's [`UNRECORDED`] prefix (`u-` and 16 hex digits, then `.`) or
    /// [`UNRECORDED`] alone (every Unrecorded jar: the broker's start, so
    /// a crash leaves none behind). Each jar's groups go with their data
    /// keys. Needs the store unlocked.
    pub const W_FORGET: u16 = 0x71;
    /// `str partition` → `u32 cookies`. "Sign out here" (navigator-ui.md
    /// §6.2): the session cookies (no expiry) of exactly that partition
    /// go; cookies with an expiry stay, and so does the jar's data key.
    /// Needs the store unlocked.
    pub const W_SIGN_OUT: u16 = 0x72;
    /// `str site` → `u32 n | n × (u8 kind | str account)`: the accounts
    /// Arca holds for a site, for the presence menu (navigator-ui.md §6.2).
    /// Kind [`ACCOUNT_PASSKEY`]: passkeys whose RP ID is the site or under
    /// it; [`ACCOUNT_PASSWORD`]: passwords in the web persona for an https
    /// endpoint at the site or under it. Names only, never a value; at
    /// most [`ACCOUNTS_MAX`]. Needs the store unlocked.
    pub const W_ACCOUNTS: u16 = 0x73;
    /// `endpoint | str partition | str path` → the `document.cookie`
    /// string (`n=v; n2=v2`, as a `Cookie` header orders them) of the
    /// cookies a request to that host and path in that partition would
    /// carry, leaving out every `HttpOnly` one (arca.md §8.1, decision 4:
    /// script-readable cookies are the page's own by the web's contract).
    /// For a cookied view's converter. Needs the store unlocked.
    pub const W_SCRIPT_COOKIES: u16 = 0x74;
    /// `endpoint | str partition | str path | str line` → empty: keep a
    /// cookie a page's script wrote (`document.cookie = line`, at the
    /// document `path`) in the partition, by the rules a `Set-Cookie` has,
    /// except that it can neither be `HttpOnly` nor replace one. Only the
    /// writes of a transition the reader took come here (the accept or
    /// continue press of a consent wall, legacy-web §5.4.1e), never
    /// exploration's. Needs the store unlocked.
    pub const W_SCRIPT_SET_COOKIE: u16 = 0x75;
    /// `handle[16] | endpoint | str partition` → `handle[16]`: what the
    /// person typed into Arca's field in the broker's own window (its
    /// handle, bound to the broker's app) goes with a form the person
    /// pressed to send, to exactly that endpoint and partition
    /// (arca-autofill.md §3 step 5, the broker's form POST). The old
    /// handle is spent; the new one only a web courier for that endpoint
    /// and partition redeems (`FILL`), once. Typed values only, not
    /// stored items.
    pub const W_HANDLE_FOR: u16 = 0x76;
    /// Signed web broker: handle[16] → the PKCE authorization URL once.
    pub const W_MAIL_SIGN_IN: u16 = 0x77;
    /// DBSC (`tpm-boot.md` §4.5): `endpoint | str partition | str session_id`
    /// → `id[16] | pubkey_sec1[65]`. Creates a device-bound P-256 signing key
    /// (TPM-resident when TPM present; refused on known-bad firmware).
    pub const W_DBSC_CREATE: u16 = 0x78;
    /// DBSC: `endpoint | str partition | id[16] | bytes challenge` →
    /// `bytes signature_der` (ECDSA over SHA-256(challenge), signed inside TPM).
    pub const W_DBSC_SIGN: u16 = 0x79;
    /// DBSC: `endpoint | str partition | id[16]` → `pubkey_sec1[65]`.
    pub const W_DBSC_PUBKEY: u16 = 0x7A;
    /// DBSC: `endpoint | str partition | id[16]` → nothing.
    pub const W_DBSC_DELETE: u16 = 0x7B;
    pub const ACCOUNT_PASSKEY: u8 = 1;
    pub const ACCOUNT_PASSWORD: u8 = 2;
    pub const ACCOUNTS_MAX: usize = 16;
    /// The web couriers' persona (arca-courierd's `WEB_PERSONA`).
    pub const WEB_PERSONA: &str = "web";
    /// What an Unrecorded trail's partitions begin with (navigator-ui.md
    /// §2.4): `u-<16 hex>.<site>`, one jar per trail.
    pub const UNRECORDED: &str = "u-";

    /// Whether `p` may be a `W_FORGET` prefix.
    pub fn forget_prefix_ok(p: &str) -> bool {
        p == UNRECORDED
            || (p.len() == UNRECORDED.len() + 17
                && p.starts_with(UNRECORDED)
                && p.ends_with('.')
                && p[UNRECORDED.len()..p.len() - 1].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    }
}

/// Sigillum's ops (0x90..): only `sigillumd` (the `ARCA_SERVICES` entry
/// named [`crate::passkey::SIGILLUM`]). Arca is the platform authenticator
/// (arca.md §8.4, sigillum.md §9.2): a passkey is a P-256 key item whose
/// recipient is the RP ID, in the user's main persona, class
/// while-unlocked. Its credential id is its item id. Arca builds the
/// authenticator data itself (RP ID hash from the item's recipient, flags,
/// counter 0, AAGUID zero), so `sigillumd` can't have it sign for another
/// RP. `sigillumd` runs the sheet and the press first; `u8 uv` is 1 only
/// after its `VERIFY_USER` succeeded.
pub mod sigillum_op {
    /// `str user | str rp_id | bytes user_handle (1..=64) | str name | str
    /// display_name | u8 uv [| u8 device_bound]` → `id[16] | bytes auth_data`
    /// (with the attested credential data). A passkey for the same RP and user
    /// handle is replaced, as platform authenticators do. When `device_bound == 1`,
    /// creates a TPM-resident P-256 key (`BE = 0`, refused on known-bad firmware).
    pub const P_CREATE: u16 = 0x90;
    /// `str user | str rp_id | id[16] | u8 uv | client_data_hash[32]` →
    /// `bytes auth_data | bytes signature (DER) | bytes user_handle`.
    pub const P_ASSERT: u16 = 0x91;
    /// `str user | str rp_id` → `u32 n | n × (id[16] | bytes user_handle |
    /// str name | str display_name)`, for the sheet and for
    /// `excludeCredentials`.
    pub const P_LIST: u16 = 0x92;
}

/// Passwords' ops (0x100..0x10F, passwords.md §3): only
/// [`crate::label::Label::Passwords`], for the person and persona of its
/// connection. A sign-in is a `Kind::Password` item for an `https` site (in
/// the web persona), an app (in the main persona), or one of an app's
/// servers (`KEEP_FOR`/`GRANTED` copies in that app's persona, flagged
/// [`APP_SERVER`]; listed so a delete or a reused password is never hidden
/// in them, and never moved to another recipient); the Atrium persona
/// Personal holds them all until sign-ins are kept per persona (another
/// persona is answered `UNSUPPORTED`). Show, a site change, Delete, Put
/// Back and passkey Delete each answer `NEEDS_VERIFICATION` first: Sigillum's
/// sheet, with words arcad writes naming the item, is the person's yes for
/// that one request.
///
/// A recipient on the wire is text: `https://host[:port]`,
/// `app:<publisher hex>/<app id>`, or for an app's server
/// `<scheme>://host:port` (shown only; `PW_SET` takes it back unchanged).
pub mod pw_op {
    /// (empty, or the page before's last row as `u64 created | id[16]`) →
    /// `u32 n | u8 more | n × (id[16] | str recipient | str account | u64
    /// created | u64 updated | u8 flags)`; flags [`REUSED`],
    /// [`VERIFY_EACH_USE`] and [`APP_SERVER`]. One page: the rows after that
    /// one, by (created, id), that fit one frame; `more` says ask again
    /// after this page's last row. Reused is worked out at the first page.
    pub const PW_LIST: u16 = 0x100;
    /// `id[16]` → the value, after the sheet.
    pub const PW_REVEAL: u16 = 0x101;
    /// `u8 new | [id[16] if not new] | str recipient | str account | u8 value
    /// (0 keep, 1 given, 2 generate) | [bytes value if given]` → `id[16]`.
    /// Moving an existing item to another recipient, and any change to a
    /// verify-each-use item, needs the sheet. A new value for an existing
    /// item puts the old one in Recently deleted first.
    pub const PW_SET: u16 = 0x102;
    /// `id[16]` → nothing, after the sheet: the item goes to Recently
    /// deleted, and every handle to it is dropped.
    pub const PW_DELETE: u16 = 0x103;
    /// (empty, or the last row's `u64 created | id[16]`) → passkeys: `u32 n
    /// | u8 more | n × (id[16] | str rp_id | str account | u64 created)`,
    /// metadata only, paged as [`PW_LIST`].
    pub const PW_PASSKEYS: u16 = 0x104;
    /// `id[16]` → nothing, after the sheet.
    pub const PW_DELETE_PASSKEY: u16 = 0x105;
    /// (empty, or the last row's `u64 deleted | id[16]`) → Recently
    /// deleted, as [`PW_LIST`] but by (deleted, id); `updated` is when it
    /// was deleted.
    pub const PW_DELETED: u16 = 0x106;
    /// `id[16]` → nothing, after the sheet: back with its site or app.
    pub const PW_RESTORE: u16 = 0x107;
    pub const FIRST: u16 = 0x100;
    pub const LAST: u16 = 0x10F;
    pub const REUSED: u8 = 1;
    pub const VERIFY_EACH_USE: u8 = 2;
    /// A password an app keeps for one of its servers.
    pub const APP_SERVER: u8 = 4;
    /// The most rows one page carries (fewer when they don't fit a frame).
    pub const MAX_LIST: usize = 4096;
    /// How long Recently deleted keeps an item, seconds. It keeps at most
    /// `caps::ITEMS_PER_GROUP` for one Arca persona and class: one more
    /// lets the oldest go for good.
    pub const KEEP_DELETED: u64 = 30 * 86_400;
    /// The service recipient Recently deleted items are moved to; no
    /// service may be configured under this name.
    pub const DELETED: &str = "arca-deleted";
    /// The longest password Passwords sets.
    pub const MAX_VALUE: usize = 1024;
}

/// A workspace's asks, relayed by portcullisd (passwords.md §12.1).
pub mod ws_op {
    /// Root only (portcullisd, after the person's press in the Terminal):
    /// `str user | str persona | str workspace | u16 op | body`, run as
    /// `Label::Workspace`. arcad decides what a workspace may do: of the
    /// Passwords ops, `PW_LIST`, `PW_SET` for a new sign-in with a
    /// generated password, and `PW_DELETE` after the sheet.
    pub const WS_ASK: u16 = 0x110;
}

/// Network shares' ops (0xA0..), network-shares.md §5. A share is
/// `crate::share::read_share`'s wire. Items for a share live in the user's
/// main persona with the share as recipient, class while-unlocked (a lock
/// unmounts shares, §7).
pub mod share_op {
    /// File manager: save what the user typed (or picked) in the file
    /// manager's own credential field as the password for a share:
    /// `handle[16] | share | str account` → `id[16]`. The handle is redeemed
    /// here, for the file manager itself; an item for the same share and
    /// account is replaced.
    pub const SH_SAVE: u16 = 0xA0;
    /// File manager: mint an Ed25519 key for a share: `share | str account`
    /// → `id[16] | pubkey[32]`. The key never leaves Arca; the share server
    /// has Arca sign with it.
    pub const SH_MINT: u16 = 0xA1;
    /// File manager: → `u32 n | n × (share | id[16] | u16 kind | str
    /// account)`, the saved shares' items.
    pub const SH_LIST: u16 = 0xA2;
    /// File manager: `share | id[16]` → nothing.
    pub const SH_DELETE: u16 = 0xA3;

    /// Share server, after its handshake: `key[32]` (the identity the
    /// server proved) → `u32 n | n × (id[16] | u16 kind | str account)`.
    pub const SH_ITEMS: u16 = 0xA8;
    /// Share server: `key[32] | id[16]` → `bytes value`, a password.
    pub const SH_FILL: u16 = 0xA9;
    /// Share server: `key[32] | id[16]` → `pubkey[32]`.
    pub const SH_PUBKEY: u16 = 0xAA;
    /// Share server: `key[32] | id[16] | bytes msg` → `sig[64]`, the SSH
    /// user-auth signature (RFC 4252 §7) with the share's key.
    pub const SH_SIGN: u16 = 0xAB;
}

/// Tessera volume keys (0xB0..), tessera-encryption.md §4.3: only the
/// services in [`crate::volume::SERVICES`]. The key never appears in a reply.
/// `owner` is `str user | str persona`; user [`crate::server::MACHINE_USER`]
/// with persona [`crate::server::MACHINE_PERSONA`] is the machine store.
/// First-boot restore from a backup disk (backup.md §15.7): root only
/// (uid 0), only before the first account, never once one was made.
pub mod rs_op {
    /// `recovery[32] | disk uuid[16] | key_id[16] | u8 n | slot[256] x n`
    /// (n 1..=8, the disk's slots) → empty. arcad opens the type 4 slot
    /// whose fingerprint is the typed key's, loads the disk's key into the
    /// kernel for `(key_id, uuid, group 0)`, and holds the key until RS_END.
    pub const RS_BEGIN: u16 = 0xF0;
    /// `disk uuid[16] | u64 group | bytes envelope` → `str user | str
    /// persona`: one `.horreum/<group>.key`, opened with the held key.
    pub const RS_ENVELOPE: u16 = 0xF1;
    /// → empty: zero what is held.
    pub const RS_END: u16 = 0xF2;
    /// `u32 total | u32 offset | bytes part` (parts of at most
    /// [`super::volume_op::STORE_PART`], in order, from offset 0) → `u8 0`
    /// while parts are missing, then `u8 1 | u64 made-at | u32 n | n ×
    /// str persona`: the disk's `.horreum/arca/<user>.store` (backup.md
    /// §15.13), its MAC checked with the backup key the held recovery key
    /// gives, for the held envelopes' user and disk. After an envelope;
    /// offset 0 again starts over. The personas named come back locked, or
    /// not at all where their secret was the old computer's TPM's.
    pub const RS_STORE: u16 = 0xF3;
    pub const FIRST: u16 = RS_BEGIN;
    pub const LAST: u16 = RS_STORE;
    /// The most envelopes one restore holds.
    pub const MAX_ENVELOPES: usize = 64;
}

pub mod volume_op {
    /// `owner | uuid[16] | u64 group | str label` → `key_id[16]`. arcad
    /// makes the key, stores it (class after-first-unlock) and loads it
    /// into the kernel. Needs the owner's store unlocked.
    pub const VK_MINT: u16 = 0xB0;
    /// `owner | key_id[16] | uuid[16] | u64 group` → nothing. Loads the key
    /// with its high-water mark if the owner's store is unlocked and holds
    /// that key for exactly that scope; `DENIED` otherwise, `LOCKED` if
    /// the store is locked. Already loaded: `OK`.
    pub const VK_LOAD: u16 = 0xB1;
    /// `owner | key_id[16]` → `u64 high_water`: the kernel's highest
    /// committed generation under the key, raised into the item. Works
    /// while the screen is locked.
    pub const VK_RECORD: u16 = 0xB2;
    /// `owner | key_id[16]` → nothing: crypto-erase (§9). The kernel drops
    /// the key and the item is deleted. Needs Sigillum's `VERIFY_USER`
    /// (`NEEDS_VERIFICATION` first).
    pub const VK_FORGET: u16 = 0xB3;
    /// `str user | key_id[16] | uuid[16] | u64 group` → the persona's name,
    /// a NUL, and the label the stick was minted with (UTF-8): a
    /// stick was plugged in (tessera-encryption.md §7.2). Looks for the key
    /// in every persona of the user's store and loads it as `VK_LOAD` does;
    /// the reply names the persona it belongs to. `DENIED`: not this
    /// person's (the stick shows Locked), `LOCKED` if the store is.
    pub const VK_FIND: u16 = 0xB4;
    /// `owner | key_id[16] | uuid[16]` → `slot[256] | code`: a recovery
    /// code for the owner's key (tessera-encryption.md §7.4), and the slot
    /// (type 3) that opens it, for the kernel to write at format. The code
    /// is ASCII, `XXXXX-` × 6, shown to the person once; arcad keeps
    /// neither.
    pub const VK_RECOVERY: u16 = 0xB5;
    /// `owner | key_id[16] | uuid[16] | slot[256] | u8 keep | str code
    /// [| handle[16] when code is empty]` → the stick's name from its slot
    /// (empty if it has none): a stick from
    /// elsewhere, opened with its recovery code. With a handle, the code is
    /// what the person typed into Arca's field (`U_HOLD` with
    /// `HOLD_FOR_RECOVERY`, as the same user); `DENIED` if it isn't one.
    /// arcad unwraps the key from the slot; with `keep` it stores it in the
    /// owner's persona (high-water 0) as if minted here. Then it loads it.
    /// `DENIED`: the code isn't this slot's; `MALFORMED`: not a code.
    pub const VK_ADOPT: u16 = 0xB6;
    /// `owner | key_id[16] | uuid[16]` → nothing: "This stick is older
    /// than the last time it was used here. Open read-only?" (§8). Needs
    /// Sigillum's `VERIFY_USER` (`NEEDS_VERIFICATION` first). arcad reloads
    /// the key `TKEY_LOAD_OLDER_RO`: it opens the copy below its high-water
    /// mark, and the kernel refuses every writable mount with it. The
    /// item's mark is unchanged.
    pub const VK_OLDER: u16 = 0xB7;
    /// `owner | key_id[16] | uuid[16]` → `u64` generation: "Use this copy
    /// as current" for an older copy opened read-only (§8), and unmounted
    /// since. Needs Sigillum's `VERIFY_USER`. arcad lowers the item's
    /// high-water mark to the generation the kernel saw mounted (`TKEY_GEN`,
    /// never a number from the caller) and reloads the key as usual, so
    /// the copy mounts writable. `DENIED` if no older copy was opened.
    pub const VK_CURRENT: u16 = 0xB8;
    /// `owner | key_id[16]` → nothing: a removed persona's folder key
    /// (tessera-encryption.md §10, E4.6). Only atrium-volumes, only a key
    /// group's key (scope group ≠ 0): the item is deleted and the kernel
    /// drops the key, so atrium-volumes can crypto-erase the group.
    /// portcullisd had Sigillum verify the person for the removal, so no
    /// second `VERIFY_USER` here; and root could delete those folders
    /// anyway. `DENIED` for a stick's key or an unknown id.
    pub const VK_RETIRE: u16 = 0xB9;
    /// `owner` (user | persona) → `u32` items destroyed: a removed
    /// persona's whole Arca partition (personas.md §4.1, tessera-encryption
    /// §9, E5). Only atrium-volumes, never Personal (`personal`, `main`),
    /// the store unlocked. Every volume key of the persona the kernel holds
    /// is dropped first (its folders' group key, already retired by then,
    /// and its sticks' keys: they show Locked from then on), then every
    /// item of the persona, of every recipient and class, goes with its
    /// group's data key. portcullisd had Sigillum verify the removal.
    pub const PERSONA_DESTROY: u16 = 0xBA;
    /// `owner` (user | persona) → nothing: rotate a persona's TPM wrapping
    /// secret (`tpm-boot.md` §4.5, `tessera-encryption.md` §9). Only
    /// `atrium-volumes` or `dispensatord`, user store unlocked.
    pub const PERSONA_ROTATE: u16 = 0xBB;
    /// `owner | uuid[16]` → empty, or `key_id[16] | u64 group | key
    /// uuid[16]` (backup.md §15.7 step 7), atrium-volumes only: the
    /// persona's folder key restored from a backup disk, bound now to this
    /// volume (scope `key_id | uuid | group`) and loaded with
    /// `TKEY_LOAD_RESTORED`, so GROUP_ADOPT makes its group here once with
    /// the old key uuid. Empty: nothing restored for this persona. The
    /// body ends with a byte: 0 binds and loads (again, after a failed
    /// attempt: the restored item stays); 1, sent once the group is made,
    /// deletes the restored item. DENIED when the persona has another
    /// group key bound to this volume.
    pub const VK_RESTORED: u16 = 0xBF;
    /// `owner | disk uuid[16]` → `key_id[16] | u64 group | key_uuid[16]`:
    /// "Back up <persona> to this disk" (backup.md §13.2). Only
    /// dispensatord, the store unlocked, for a disk whose own key the user
    /// holds (`DENIED` otherwise), after Sigillum's `VERIFY_USER` with
    /// words naming the persona and the disk by that key's name
    /// (`NEEDS_VERIFICATION` first). arcad stores a copy of the persona's
    /// one key group key scoped to the disk ([`crate::volume::COPY_SCOPE_LEN`])
    /// and loads it for the disk's uuid; the reply is what
    /// `TESSERA_IOC_GROUP_ADOPT` needs. Asked again for the same disk, the
    /// same copy. `UNSUPPORTED`: the persona has no key group, or more
    /// than one.
    pub const GK_ADOPT: u16 = 0xBC;
    /// `str user | disk uuid[16]` → `u32 n | n × (key_id[16] | u64 group)`:
    /// a backup disk was mounted, or its person logged in. Only
    /// dispensatord. arcad loads the copies it holds for that disk in each
    /// of the user's unlocked personas (a locked persona's stays out).
    pub const GK_LOAD: u16 = 0xBD;
    /// `owner | disk uuid[16]` → nothing: "Stop backing
    /// up <persona> here". Only dispensatord, after Sigillum's
    /// `VERIFY_USER`. The copy item goes and the kernel drops its key; the
    /// versions stay on the disk, sealed. `DENIED`: no copy for that disk.
    pub const GK_DROP: u16 = 0xBE;
    /// `str user | disk uuid[16] | u64 group | str names` → `mac[32]`:
    /// the MAC a backup disk's folder names file carries (backup.md
    /// §15.12), under the user's backup key, so only this person's Arca
    /// (here or on a new computer with the recovery key) makes one. Only
    /// dispensatord; `DENIED` for a store without the backup key.
    pub const GK_NAMES: u16 = 0x1B0;
    /// `str user | disk uuid[16] | u32 offset` → `u32 total | bytes`: the
    /// person's store copy for a backup disk (backup.md §15.13), a part at
    /// a time (frames are at most [`super::MAX_FRAME`]). Offset 0 makes
    /// the copy and holds it; later offsets read the held copy of the same
    /// user and disk, made less than [`STORE_HOLD_SECS`] ago (`DENIED`
    /// otherwise). Only dispensatord; the store unlocked with a recovery
    /// public key and the backup key (`DENIED` otherwise).
    pub const GK_STORE: u16 = 0x1B1;
    /// The most bytes of one GK_STORE part.
    pub const STORE_PART: usize = 48 * 1024;
    pub const STORE_HOLD_SECS: u64 = 60;
    /// The most bytes of names GK_NAMES takes.
    pub const NAMES_MAX: usize = 64 * 277;
    pub const SLOT_LEN: usize = crate::recovery::SLOT_LEN;
    pub const CODE_MAX: usize = 64;
    /// Longest label.
    pub const LABEL_MAX: usize = 128;
}

/// The SSH agent's ops (0xC0..), arca.md §9.1: only the `ARCA_SERVICES`
/// entry named [`crate::ssh::SERVICE`]. Keys are Ed25519 items in the
/// owner's persona with that service as recipient, while-unlocked or verify-each-use;
/// an item's scope holds the workspaces it is granted to, one name a line.
/// `owner` is `str user | str persona`. The agent names the owner and the
/// workspace from the kernel's peer uid and the launch registry (it is the
/// one service trusted to); the private key never leaves arcad.
pub mod ssh_op {
    /// The person (through the agent's control socket): `owner | str
    /// comment [| u8 class [| u16 kind]]` → `id[16] | pubkey`. The class is
    /// while-unlocked or verify-each-use; the kind `Ed25519` (the default,
    /// pubkey 32 bytes) or `P256` (an SSH `ecdsa-sha2-nistp256` key that
    /// also signs bundles; pubkey the 65-byte uncompressed point).
    pub const SA_MINT: u16 = 0xC0;
    /// The person: `owner` → `u32 n | n × (id[16] | u16 kind | bytes pubkey
    /// | str comment | str grants)`, grants newline-separated: keys
    /// (`Ed25519`, `P256`) and HTTPS tokens (`ApiKey`, pubkey empty, comment
    /// `host username`).
    pub const SA_LIST: u16 = 0xC1;
    /// The person: `owner | id[16] | str workspace` → nothing.
    pub const SA_GRANT: u16 = 0xC2;
    /// The person: same body → nothing.
    pub const SA_REVOKE: u16 = 0xC3;
    /// The person: `owner | id[16]` → nothing.
    pub const SA_DELETE: u16 = 0xC4;
    /// A workspace's agent connection: `owner | str workspace` → `u32 n |
    /// n × (id[16] | u16 kind | bytes pubkey | str comment)`, the keys
    /// granted to it.
    pub const SA_KEYS: u16 = 0xC5;
    /// A workspace's agent connection: `owner | str workspace | id[16] |
    /// bytes msg` → `sig[64]` (Ed25519; for P-256, ECDSA over SHA-256(msg)
    /// as `r[32] | s[32]`). `DENIED` unless the key is granted to it. A
    /// verify-each-use key requires a successful Sigillum security-key ceremony.
    pub const SA_SIGN: u16 = 0xC6;
    /// portcullisd, through the agent, when a workspace is deleted: `owner |
    /// str workspace` → `u32 n`, the keys whose grant to it went.
    pub const SA_FORGET: u16 = 0xC7;
    /// The person: an HTTPS token for git or a registry on `host` (dev-tools.md
    /// §8): `owner | str host | str username | bytes token` → `id[16]`. A
    /// token for the same host and username is replaced (its grants kept).
    pub const SA_TOKEN_ADD: u16 = 0xC8;
    /// A workspace's agent connection (git-credential-arca): `owner | str
    /// workspace | str host` → `str username | bytes token`, the first token
    /// for that host granted to it. `DENIED` if none is.
    pub const SA_TOKEN_GET: u16 = 0xC9;
    /// Longest token.
    pub const TOKEN_MAX: usize = 4096;
    /// Longest comment.
    pub const COMMENT_MAX: usize = 256;
}

/// Secure Boot machine Platform Key (`PK`) ops (0xD0.., `tpm-boot.md` §6.3):
/// only the `ARCA_SERVICES` entry named [`sb_op::SERVICE`]. The PK private
/// scalar is stored in the machine store (`Kind::P256`, `Shape::Key`), sealed
/// under `machine.tpm` / `machine.key`, never released, and refused (`LOCKED`)
/// whenever P5 boot trust or TPM unsealing fails.
pub mod sb_op {
    /// Service name in `ARCA_SERVICES` permitted to archive/use the machine PK.
    pub const SERVICE: &str = "atrium-secureboot";
    /// Account name for the single machine Platform Key entry in the machine store.
    pub const PK_ACCOUNT: &str = "atrium-platform-key";
    /// Maximum X.509 DER certificate size stored with the PK (`<= caps::SCOPE`).
    pub const PK_CERT_MAX: usize = 4096;
    /// Mint a fresh P-256 PK + self-signed X.509 DER cert inside `arcad` and
    /// archive it in the machine store:
    /// `u8 replace (0|1) | str common_name` → `id[16] | pubkey_sec1[65] | cert_sha256[32] | bytes cert_der`.
    pub const SB_PK_MINT: u16 = 0xD0;
    /// Archive an explicit P-256 PK scalar + matching self-signed X.509 DER cert:
    /// `u8 replace (0|1) | scalar[32] | bytes cert_der` → `id[16] | pubkey_sec1[65] | cert_sha256[32]`.
    pub const SB_PK_ARCHIVE: u16 = 0xD1;
    /// Retrieve archived PK public metadata (never the private key):
    /// empty → `id[16] | pubkey_sec1[65] | cert_sha256[32] | bytes cert_der`.
    pub const SB_PK_INFO: u16 = 0xD2;
    /// Sign a Secure Boot `EFI_SIGNATURE_LIST` payload into an
    /// `EFI_VARIABLE_AUTHENTICATION_2` bundle using the archived PK:
    /// `u8 var_kind (1=PK, 2=KEK, 3=db) | timestamp[16] | bytes payload_esl` →
    /// `bytes auth_var_bundle`.
    pub const SB_PK_SIGN_AUTH: u16 = 0xD3;
}

/// Tessera Full Disk Encryption ops (`0xE0..=0xE6`, `docs/spec/tessera-fde.md`):
/// restricted to [`fde_op::SERVICES`] (`atrium-fde`, `atrium-oobe`, `atrium-liveupd`).
/// `FDE_MK` is stored only in the machine store (`Kind::FdeMasterKey`, `Shape::Key`)
/// and NEVER leaves `arcad`.
pub mod fde_op {
    pub const SERVICES: [&str; 3] = ["atrium-fde", "atrium-oobe", "atrium-liveupd"];
    pub const ACCOUNT_MK: &str = "tessera-fde-master";

    /// empty -> `u8 active | u8 enc_suite | u8 nvols | u8 exported | u32 flags | key_id[16] | str mode | u8 has_stored_mk`.
    pub const FDE_STATUS: u16 = 0xE0;
    /// empty -> `key_id[16] | u8 enc_suite | u32 flags` (consumes `TKEY_FDE_EXPORT_ONCE`).
    pub const FDE_IMPORT: u16 = 0xE1;
    /// `bytes hdr[6576] | bytes new_pin | signer_x[32] | signer_y[32] | u8 pcr7_bound` -> `bytes new_hdr[6576]`.
    pub const FDE_SET_PIN: u16 = 0xE2;
    /// `bytes hdr[6576] | signer_x[32] | signer_y[32] | u8 pcr7_bound` -> `bytes new_hdr[6576]`.
    pub const FDE_CLEAR_PIN: u16 = 0xE3;
    /// `bytes hdr[6576] | bytes new_passphrase | u32 mem_kib | u32 time` -> `bytes new_hdr[6576]`.
    pub const FDE_CHANGE_PASSPHRASE: u16 = 0xE4;
    /// `bytes hdr[6576] | u32 mem_kib | u32 time` -> `bytes new_hdr[6576] | str formatted_code`.
    pub const FDE_ROTATE_RECOVERY: u16 = 0xE5;
    /// `bytes hdr[6576] | u64 nv_counter | u64 gen_root | u64 gen_root_a | u64 gen_root_b | u64 gen_data | u8 bump_tpm_nv`
    /// -> `bytes new_hdr[6576] | bytes new_hwm[128]`.
    pub const FDE_UPDATE_HDR_MAC: u16 = 0xE6;
}

/// Courier ops (0x80..): only a courier's uid, for its own endpoint.
pub mod courier_op {
    /// After TLS is up: `u8 n | n × (u8 source | ref[16])` → `n × bytes
    /// value`, all or nothing. Source 1 = an item id, 2 = a credential
    /// handle (redeemed once).
    pub const FILL: u16 = 0x80;
    /// A `Set-Cookie` from the endpoint: `str name | bytes value | bytes
    /// attributes (the text after the first ';') | str request path` →
    /// nothing. Arca validates it (arcad::cookie); DENIED = ignored.
    pub const SET_COOKIE: u16 = 0x81;
    /// After TLS is up: `str request path [| ticket[16] | u8 method | str
    /// query [| str origin]]` → the `Cookie` header value for that request
    /// (empty: none). `origin` is the request's `Origin` header, which
    /// only a ticket whose initiator is on its site allows (DENIED, the
    /// ticket unspent, otherwise; navigator-islands.md I6.5).
    /// An app's courier sends no ticket and gets every matching cookie. A
    /// web courier (its label has a partition) must redeem the broker's
    /// ticket for exactly this request — its method, path and query; SameSite
    /// goes by the ticket. A web courier's SET_COOKIE carries the same
    /// ticket at its end.
    pub const COOKIES: u16 = 0x82;
    /// The longest `origin` a COOKIES names.
    pub const ORIGIN_MAX: usize = 300;

    /// A mail courier's login (mail.md §5.2), after TLS is up and only for
    /// a courier whose label is a mail scheme: `u8 source (1 item) | ref[16]`
    /// → `str account | bytes value | u8 kind` ([`LOGIN_PASSWORD`] or
    /// [`LOGIN_OAUTH`], whose value is an OAuth grant record). Password and
    /// OAuth token items only.
    pub const LOGIN: u16 = 0x83;
    pub const LOGIN_PASSWORD: u8 = 1;
    pub const LOGIN_OAUTH: u8 = 2;
    /// A mail courier hands back the grant the provider rotated (mail.md
    /// §5.3), for the item it just logged in with, and only an OAuth one:
    /// `u8 source (1 item) | ref[16] | bytes grant` → nothing.
    pub const REFRESHED: u16 = 0x85;
    /// Only the Microsoft HTTPS courier in the session's partition.
    pub const MAIL_CODE: u16 = 0x86;
    pub const MAIL_GRANT: u16 = 0x87;
    pub const MAIL_REFRESH_BEGIN: u16 = 0x88;
    pub const MAIL_REFRESH_FINISH: u16 = 0x89;
    pub const MAIL_REFRESH_CANCEL: u16 = 0x8a;
    pub const LOGIN_ACCESS: u8 = 3;
    /// A courier reports an exact anomaly (arca.md §10) before it ends its
    /// client: `u8 code | str detail` → nothing. Logged, never a value.
    pub const ANOMALY: u16 = 0x84;

    /// [`ANOMALY`] codes.
    pub mod anomaly {
        /// A mail courier's client sent a refused command after login
        /// (`LOGIN`, `AUTHENTICATE`, `STARTTLS`, `AUTH`, ...): the detail is
        /// the command's name.
        pub const REFUSED_COMMAND: u8 = 1;
        /// The client broke the protocol in a way the relay's parser
        /// refuses (a line or literal over its limits).
        pub const MALFORMED: u8 = 2;
    }
    /// Longest [`ANOMALY`] detail.
    pub const ANOMALY_DETAIL_MAX: usize = 32;

    pub const SOURCE_ITEM: u8 = 1;
    pub const SOURCE_HANDLE: u8 = 2;
    /// Most slots one request fills.
    pub const MAX_SLOTS: usize = 8;
}

/// An endpoint on the wire, https or a mail scheme: `u8 scheme | str host |
/// u16 port`. For storing and listing an app's items and for asking for a
/// courier; the web broker's ops take https only ([`read_endpoint`]).
pub fn read_endpoint_any(r: &mut arca_store::codec::Reader<'_>) -> Result<arca_store::Recipient, arca_store::Error> {
    use arca_store::model::caps;
    let scheme = arca_store::Scheme::from_u8(r.u8()?).ok_or(arca_store::Error::BadRecipient)?;
    let host = r.str(caps::HOST)?;
    let port = r.u16()?;
    if scheme != arca_store::Scheme::Https && !scheme.is_mail() {
        return Err(arca_store::Error::BadRecipient);
    }
    arca_store::Recipient::endpoint(scheme, host, port, None)
}

pub fn write_endpoint_scheme(w: &mut arca_store::codec::Writer, scheme: arca_store::Scheme, host: &str, port: u16) {
    w.u8(scheme as u8);
    w.str(host);
    w.u16(port);
}

/// An endpoint on the wire: `u8 scheme (1 https) | str host | u16 port`.
pub fn read_endpoint(r: &mut arca_store::codec::Reader<'_>) -> Result<arca_store::Recipient, arca_store::Error> {
    use arca_store::model::caps;
    let scheme = r.u8()?;
    let host = r.str(caps::HOST)?;
    let port = r.u16()?;
    if scheme != arca_store::Scheme::Https as u8 {
        return Err(arca_store::Error::BadRecipient);
    }
    arca_store::Recipient::endpoint(arca_store::Scheme::Https, host, port, None)
}

pub fn write_endpoint(w: &mut arca_store::codec::Writer, host: &str, port: u16) {
    w.u8(arca_store::Scheme::Https as u8);
    w.str(host);
    w.u16(port);
}

/// Reply status. Every refusal about an item that isn't the caller's own
/// is `DENIED`, whether it exists or not.
pub mod status {
    pub const OK: u8 = 0;
    /// EACCES: not yours, no such item, or this op isn't for your kind of peer.
    pub const DENIED: u8 = 1;
    pub const LOCKED: u8 = 2;
    pub const NEEDS_VERIFICATION: u8 = 3;
    pub const MALFORMED: u8 = 4;
    /// The peer uid is not a launched app Arca will serve.
    pub const UNKNOWN_PEER: u8 = 5;
    pub const FULL: u8 = 6;
    pub const INTERNAL: u8 = 7;
    /// Your own app-held item, but the user hasn't granted it to you.
    pub const GRANT_REQUIRED: u8 = 8;
    pub const WRONG_ROOT: u8 = 9;
    pub const EXISTS: u8 = 10;
    /// A key item: it is used, never released.
    pub const NOT_RELEASABLE: u8 = 11;
    /// The op isn't supported for this kind or class (yet).
    pub const UNSUPPORTED: u8 = 12;
    /// Vestibulum only: this user has no store yet (V_CREATE it).
    pub const NO_STORE: u8 = 13;
    /// TPM dictionary-attack lockout is active (`TPM_RC_LOCKOUT`).
    pub const TPM_LOCKOUT: u8 = 14;
    /// A TPM-enrolled user store requires a Vestibulum recovery key.
    pub const RECOVERY_REQUIRED: u8 = 15;
    /// TPM firmware advisory refuses device-bound signing keys (§4.6).
    pub const TPM_FIRMWARE_UNTRUSTED: u8 = 16;
    /// Too many wrong passcodes in a row for this store: `u32 seconds` until the
    /// next one is looked at ([`crate::guess`]).
    pub const TOO_MANY_GUESSES: u8 = 17;
}

/// Validate a 4-byte little-endian frame length against `[min, MAX_FRAME]`.
pub(crate) fn checked_frame_len(len: [u8; 4], min: usize) -> Option<usize> {
    let n = u32::from_le_bytes(len) as usize;
    (min..=MAX_FRAME).contains(&n).then_some(n)
}

/// Read one frame into locked memory. `Ok(None)` at a clean end of stream.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<LockedBuf>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = checked_frame_len(len, 2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame length"))?;
    let mut buf = LockedBuf::zeroed(n)?;
    r.read_exact(buf.as_mut())?;
    Ok(Some(buf))
}

/// Write a reply frame. The body may be secret (RELEASE); it goes straight
/// from locked memory to the socket.
pub fn write_reply(w: &mut impl Write, status: u8, body: &[u8]) -> io::Result<()> {
    let n = 1usize
        .checked_add(body.len())
        .filter(|&n| n <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "reply too large"))?;
    w.write_all(&(n as u32).to_le_bytes())?;
    w.write_all(&[status])?;
    w.write_all(body)?;
    w.flush()
}

/// Write a request frame (clients and tests).
pub fn write_request(w: &mut impl Write, op: u16, body: &[u8]) -> io::Result<()> {
    let n = 2usize
        .checked_add(body.len())
        .filter(|&n| n <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "request too large"))?;
    w.write_all(&(n as u32).to_le_bytes())?;
    w.write_all(&op.to_le_bytes())?;
    w.write_all(body)?;
    w.flush()
}

/// Read a reply frame (clients and tests): `(status, body)`.
pub fn read_reply(r: &mut impl Read) -> io::Result<(u8, LockedBuf)> {
    let (status, len) = reply_header(r)?;
    let mut body = LockedBuf::zeroed(len)?;
    r.read_exact(body.as_mut())?;
    Ok((status, body))
}

/// Replies ordinary app jails may receive without the privilege to lock memory.
/// The verifier, credentials and cookie values are never among these replies.
pub enum AppReply {
    Empty,
    MailItems,
    Ticket,
    Count,
    AuthorizationUrl,
    /// The per-message key is readable by the authorized Mail client.
    SmimeContentKey,
    SmimeCertificates,
}

/// Enforce exact status/length expectations before allocating for an ordinary app reply.
pub(crate) fn app_reply_valid_len(status: u8, kind: &AppReply, len: usize) -> bool {
    if status != status::OK {
        return len == 0;
    }
    match kind {
        AppReply::Empty => len == 0,
        AppReply::MailItems => len == 32,
        AppReply::Ticket => len == 16,
        AppReply::Count => len == 4,
        AppReply::AuthorizationUrl => (1..=8192).contains(&len),
        AppReply::SmimeContentKey => matches!(len, 16 | 32),
        AppReply::SmimeCertificates => (4..=4 + SMIME_CERTS_MAX * (4 + SMIME_CERT_MAX)).contains(&len),
    }
}

pub fn read_app_reply(r: &mut impl Read, kind: AppReply) -> io::Result<(u8, Vec<u8>)> {
    let (status, len) = reply_header(r)?;
    if !app_reply_valid_len(status, &kind, len) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid app reply length"));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok((status, body))
}

fn reply_header(r: &mut impl Read) -> io::Result<(u8, usize)> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = checked_frame_len(len, 1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame length"))?;
    let mut st = [0u8; 1];
    r.read_exact(&mut st)?;
    Ok((st[0], n - 1))
}

#[cfg(test)]
mod app_reply_tests {
    use super::*;

    #[test]
    fn app_replies_check_the_status_and_length_before_reading_the_body() {
        let mut frame = Vec::new();
        write_reply(&mut frame, status::OK, &[7; 16]).unwrap();
        assert_eq!(read_app_reply(&mut &frame[..], AppReply::Ticket).unwrap().1, [7; 16]);
        assert_eq!(read_app_reply(&mut &frame[..], AppReply::SmimeContentKey).unwrap().1, [7; 16]);
        assert!(read_app_reply(&mut &[49, 0, 0, 0, status::OK][..], AppReply::SmimeContentKey).is_err());
        assert!(read_app_reply(&mut &frame[..], AppReply::Count).is_err());
        assert!(read_app_reply(&mut &frame[..8], AppReply::Ticket).is_err());

        frame.clear();
        write_reply(&mut frame, status::LOCKED, &[]).unwrap();
        assert_eq!(read_app_reply(&mut &frame[..], AppReply::Ticket).unwrap(), (status::LOCKED, vec![]));
        frame.clear();
        write_reply(&mut frame, status::LOCKED, &[7]).unwrap();
        assert!(read_app_reply(&mut &frame[..], AppReply::Ticket).is_err());
        assert!(read_app_reply(&mut &[2, 32, 0, 0, status::OK][..], AppReply::AuthorizationUrl).is_err());
    }
}
