//! The fixed data format between Mail's engine and a parse jail
//! (docs/spec/mail.md §4, §7.1).
//!
//! The engine never parses a message; a parse jail does, and sends back a
//! **bounded summary** in the types below. The jail is the process a hostile
//! message may have taken over, so the engine treats every frame it reads as
//! a claim: [`FromJail::check`] holds each string, list and count to the
//! limits in [`Caps`] and refuses the frame otherwise, and the engine retires
//! a jail that sent one ("a jail that lies").
//!
//! Framing on the jail's stdin/stdout: a 4-byte big-endian length, then that
//! many bytes of postcard. A frame longer than [`MAX_FRAME`] is refused
//! before it is read.
//!
//! The conversation:
//!
//! ```text
//! engine → jail   Summarize { batch }      (≤ 64 messages, ≤ 32 MiB, one account)
//! jail → engine   Query { … }               any number of times, each answered by
//! engine → jail   Answer { … }              (a TXT record mail-sync looked up)
//! jail → engine   Summary { … }             one per message, in batch order
//! jail → engine   Done
//!
//! engine → jail   Open { … }                (one message, its own jail, §2.4)
//! jail → engine   Query / Answer …, then Opened { … }, Done
//! ```

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// Largest frame either side accepts: the 64 MiB message limit plus room for
/// the request around it.
pub const MAX_FRAME: usize = (64 << 20) + (1 << 20);
/// A batch (§4): one account's messages, at most this many and this many bytes.
pub const MAX_BATCH: usize = 64;
/// Loaded remote pictures sent with an `Open`, and the bytes of each.
pub const LOADED_MAX: usize = 64;
pub const LOADED_HEAD: usize = 64 << 10;
pub const MAX_BATCH_BYTES: usize = 32 << 20;
/// TXT lookups one message may ask for: a few DKIM keys and the DMARC record
/// (and its organizational domain's). More is a message trying to make the
/// mailbox send DNS queries for it.
pub const MAX_DKIM_QUERIES_PER_MESSAGE: u32 = 6;
pub const MAX_DMARC_QUERIES_PER_MESSAGE: u32 = 2;

/// Counts TXT lookups for one message. The parser and engine each keep
/// their own counter.
pub struct DnsBudget {
    dkim: u32,
    dmarc: u32,
}

impl Default for DnsBudget {
    fn default() -> Self {
        Self { dkim: MAX_DKIM_QUERIES_PER_MESSAGE, dmarc: MAX_DMARC_QUERIES_PER_MESSAGE }
    }
}

impl DnsBudget {
    /// Consume one lookup for an already validated query name.
    pub fn take(&mut self, name: &str) -> bool {
        let remaining = if name.split_once('.').is_some_and(|(first, _)| first.eq_ignore_ascii_case("_dmarc")) {
            &mut self.dmarc
        } else {
            &mut self.dkim
        };
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        true
    }
}


// ---- engine → jail ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToJail {
    Summarize {
        /// The account's provider `authserv-id`, for its Authentication-Results.
        authserv_id: Option<String>,
        /// The persona's own addresses, to find "my" status in an invitation.
        me: Vec<String>,
        /// Seconds since the epoch, for signature expiry.
        now: i64,
        /// The messages are header blocks only (the staged first sync,
        /// §6.4): no body, so no DKIM check yet; the verdict is `Pending`
        /// for a signed message until its whole text is summarized.
        headers_only: bool,
        /// Trusted certificates (DER) for S/MIME (the system's and the
        /// person's added ones), at most [`ROOTS_MAX`] and [`ROOTS_BYTES_MAX`].
        roots: Vec<Vec<u8>>,
        batch: Vec<Raw>,
    },
    Open {
        authserv_id: Option<String>,
        me: Vec<String>,
        now: i64,
        roots: Vec<Vec<u8>>,
        /// For an encrypted message: the unwrapped content key; the jail
        /// decrypts and the answer is about the message inside.
        key: Option<Vec<u8>>,
        /// OpenPGP keys Mail has for the sender (§10.2), to check a
        /// PGP/MIME signature: at most [`PGP_KEYS_MAX`], each at most
        /// [`PGP_KEY_MAX`] bytes.
        pgp_keys: Vec<Vec<u8>>,
        message: Raw,
        /// Remote pictures already loaded (§7.4): resource id and their
        /// first bytes (at most [`LOADED_HEAD`] each, [`LOADED_MAX`] of
        /// them). The jail reads their natural size from these, so the
        /// document keeps their real space and draws a background, which
        /// the normalizer can only draw at a known size.
        loaded: Vec<(String, Vec<u8>)>,
    },
    /// The answer to a [`FromJail::Query`]: the TXT record's text (strings
    /// joined), or `None` for no record or a failed lookup.
    Answer { query: u32, txt: Option<String> },
    /// One attachment's decoded bytes (§8), and its text for search when
    /// it has some.
    Attachment { message: Raw, which: Which, key: Option<Vec<u8>> },
    /// S/MIME (§10.1): which of `certs` (the person's, DER) the encrypted
    /// message is for, and the content key wrapped for it, to be unwrapped
    /// by whoever holds that key. The answer is [`FromJail::KeyFor`].
    KeyFor { message: Raw, certs: Vec<Vec<u8>> },
    HtmlAttachment { message: Raw, which: Which, key: Option<Vec<u8>> },
    KeyForOaep { message: Raw, certs: Vec<Vec<u8>> },
    /// Re-read the scope of one decoded calendar part for an RSVP.
    SchedulingPart { message: Raw, path: String },
    OneOffUpdate { part: Raw, identities: Vec<String> },
    /// Verify an occurrence update, weekly request or cancellation against the MIME scope.
    OccurrenceUpdate { part: Raw, identities: Vec<String>, scope: String },
}

/// Most of the person's certificates sent with a [`ToJail::KeyFor`].
pub const MY_CERTS_MAX: usize = 16;
/// Largest wrapped content key (RSA up to 8192 bits).
pub const WRAPPED_KEY_MAX: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OaepKey {
    pub cert: u32,
    pub key_bytes: u8,
    pub wrapped: Vec<u8>,
}

/// Which attachment of a message: a MIME part by its path, or the `n`th
/// file unpacked from its `winmail.dat` parts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Which { Part(String), Unpacked(u32) }

/// The longest attachment text kept for search.
pub const ATTACHMENT_TEXT_MAX: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Raw {
    /// The engine's id for the message (its index key); echoed back.
    pub id: u64,
    pub bytes: Vec<u8>,
}

// ---- jail → engine ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromJail {
    /// Look up a TXT record: only `<selector>._domainkey.<domain>` or
    /// `_dmarc.<domain>`; anything else is a lie.
    Query { query: u32, name: String },
    Summary { id: u64, result: Result<Summary, Refusal> },
    Opened { id: u64, result: Result<Opened, Refusal> },
    Attachment { id: u64, result: Result<Attached, Refusal> },
    /// The index into the certificates sent and the wrapped key, or None
    /// when the message isn't encrypted to any of them.
    KeyFor { id: u64, which: Option<(u32, Vec<u8>)> },
    /// The message's `Autocrypt:` key (§10.2), checked to be for its From
    /// address: sent before that message's `Summary`.
    Autocrypt { id: u64, addr: String, key: Vec<u8> },
    Done,
    KeyForOaep { id: u64, keys: Vec<OaepKey> },
    SchedulingPart { id: u64, result: Result<(Vec<u8>, Option<String>), Refusal> },
    IndividualUpdate { id: u64, proposal: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// Over a limit: "This message is too large to show; you can save it."
    TooLarge,
    /// Not a message at all.
    NotMail,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Summary {
    pub message_id: Option<String>,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub subject: String,
    pub date: Option<i64>,
    pub from: Vec<Address>,
    pub sender: Option<Address>,
    pub reply_to: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub list_id: Option<String>,
    pub list_unsubscribe: Vec<String>,
    pub one_click_unsubscribe: bool,
    pub wants_receipt: bool,
    pub automated: bool,
    pub parts: Vec<Part>,
    /// The body text for the index and the reading pane's plain path.
    pub text: Option<String>,
    pub preview: String,
    pub sender_check: SenderCheck,
    /// S/MIME (§10.1): a signature and what was found about it, checked
    /// only when the whole message is here.
    pub smime: Option<Smime>,
    /// The message is S/MIME encrypted (`application/pkcs7-mime`
    /// enveloped data): its body is opened with the person's key.
    pub encrypted: bool,
    pub invite: Option<Invite>,
    pub unknown_charset: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Address {
    pub name: String,
    pub addr: String,
    pub name_looks_like_address: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartKind { Multipart, Text, Html, Calendar, Inline, Message, Attachment, Signature }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// "1.2.3", IMAP's numbering, so a part can be fetched alone.
    pub path: String,
    pub kind: PartKind,
    pub content_type: String,
    pub filename: Option<String>,
    pub content_id: Option<String>,
    /// Decoded size, estimated from the encoded size.
    pub size: u64,
    /// Where the encoded body lies in the raw message.
    pub body: (u64, u64),
}

/// §7.5: what Mail shows next to the sender, from what was checked.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SenderCheck {
    Verified { domain: String, by_provider: bool },
    #[default]
    NotVerified,
    /// A key could not be fetched; check again later.
    Pending,
}

/// A signature as the parse jail checked it (mail-smime): against the
/// roots the engine sent, at `now`, for the From address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Smime {
    pub state: SmimeState,
    pub signer: Option<SmimeCert>,
    /// The issuers' names above the signer, nearest first.
    pub issuers: Vec<String>,
    pub signed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SmimeState {
    /// Signed by a certificate for From that chains to a trusted root.
    Valid,
    /// The signature matches; the certificate isn't trusted here (why).
    NotTrusted(String),
    /// Changed after signing, or unreadable (why).
    Invalid(String),
    /// Trusted, but the certificate is for these other addresses.
    WrongAddress(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmimeCert {
    pub name: String,
    pub emails: Vec<String>,
    pub issuer: String,
    pub not_before: i64,
    pub not_after: i64,
    pub sha256: [u8; 32],
    /// The certificate, DER, kept to encrypt to this sender later.
    pub der: Vec<u8>,
}

/// Largest signer certificate the engine keeps.
pub const SMIME_CERT_MAX: usize = 16 << 10;
/// Roots sent to a jail, and their bytes.
pub const ROOTS_MAX: usize = 1024;
pub const ROOTS_BYTES_MAX: usize = 4 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InviteMethod { Request, Cancel, Reply, Publish, Counter, Other }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum When { Utc(i64), Zoned { local: String, tzid: String }, Floating(String), Date(String) }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub method: InviteMethod,
    pub uid: String,
    pub sequence: u32,
    pub title: String,
    pub start: Option<When>,
    pub end: Option<When>,
    pub location: String,
    pub organizer: String,
    pub attendees: u32,
    pub my_status: Option<String>,
    pub cancelled: bool,
    pub repeats: bool,
}

/// A message being opened: its summary plus what the reading pane shows.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Opened {
    pub summary: Summary,
    /// The HTML body as a profile document (§7.3), when there is one.
    pub document: Option<Document>,
    /// The attachments, in order: files attached (a `winmail.dat`
    /// replaced by the files in it), forwarded messages, pictures that no
    /// HTML shows. Their bytes come with [`ToJail::Attachment`].
    pub attachments: Vec<Attachment>,
    /// An order, trip or booking the sender described in schema.org
    /// JSON-LD (§14.3). Shown only when the sender is verified.
    pub card: Option<Card>,
    /// A PGP/MIME signature, checked against the keys the engine sent.
    pub pgp: Option<Pgp>,
    /// PGP/MIME encrypted: reading it needs the person's key (in Arca).
    pub pgp_encrypted: bool,
}

/// OpenPGP keys sent with an `Open`, and the largest.
pub const PGP_KEYS_MAX: usize = 8;
pub const PGP_KEY_MAX: usize = 64 << 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PgpState {
    /// By a key Mail has for From.
    Valid,
    /// By a key Mail has, for another address.
    NotForFrom,
    /// By a key Mail doesn't have.
    NoKey,
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pgp {
    pub state: PgpState,
    /// The signing key's fingerprint (hex) and addresses, when Mail has it.
    pub fingerprint: Option<String>,
    pub emails: Vec<String>,
}

/// What a card is about (§14.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardKind { Order, Parcel, Flight, Train, Bus, Hotel, Table, Event, Car }

impl CardKind {
    pub fn label(self) -> &'static str {
        match self {
            CardKind::Order => "Order",
            CardKind::Parcel => "Delivery",
            CardKind::Flight => "Flight",
            CardKind::Train => "Train",
            CardKind::Bus => "Bus",
            CardKind::Hotel => "Stay",
            CardKind::Table => "Table",
            CardKind::Event => "Event",
            CardKind::Car => "Car",
        }
    }
}

/// A card's lines: Mail's own labels, the sender's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardField {
    Status, Number, Merchant, Total, Item, Carrier, Tracking, Delivery,
    Flight, Departs, Arrives, From, To, Seat, Passenger,
    Place, Address, CheckIn, CheckOut, Starts, Guests, PickUp, DropOff,
}

impl CardField {
    pub fn label(self) -> &'static str {
        match self {
            CardField::Status => "Status",
            CardField::Number => "Number",
            CardField::Merchant => "Seller",
            CardField::Total => "Total",
            CardField::Item => "Item",
            CardField::Carrier => "Carrier",
            CardField::Tracking => "Tracking",
            CardField::Delivery => "Expected",
            CardField::Flight => "Flight",
            CardField::Departs => "Departs",
            CardField::Arrives => "Arrives",
            CardField::From => "From",
            CardField::To => "To",
            CardField::Seat => "Seat",
            CardField::Passenger => "Passenger",
            CardField::Place => "Where",
            CardField::Address => "Address",
            CardField::CheckIn => "Check-in",
            CardField::CheckOut => "Check-out",
            CardField::Starts => "When",
            CardField::Guests => "Guests",
            CardField::PickUp => "Pick-up",
            CardField::DropOff => "Drop-off",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub kind: CardKind,
    /// "Order 1234", "AI 101 Delhi → Mumbai": plain text.
    pub title: String,
    pub fields: Vec<(CardField, String)>,
}

/// Most lines on a card, and longest value.
pub const CARD_FIELDS_MAX: usize = 16;
pub const CARD_VALUE_MAX: usize = 200;

/// One attachment, for the strip (§8.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub which: Which,
    /// Its name, with no path; "attachment" when it has none.
    pub name: String,
    /// What the message says it is (the type shown is from `head`).
    pub content_type: String,
    /// Decoded size.
    pub size: u64,
    /// Its first decoded bytes (at most [`ATTACHMENT_HEAD`]), so its type
    /// is decided from what it is, not what it is called.
    pub head: Vec<u8>,
}

/// How many leading bytes an attachment's type is decided from (atrium-types `HEAD`).
pub const ATTACHMENT_HEAD: usize = 4096;

/// An attachment's bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Attached {
    pub bytes: Vec<u8>,
    /// Its text, for search (text attachments now; PDFs and office files
    /// through their converters later). At most [`ATTACHMENT_TEXT_MAX`].
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Document {
    pub html: String,
    pub resources: Vec<Resource>,
    /// What was removed or could not be shown, by reason, with a count.
    pub dropped: Vec<(String, u32)>,
    /// The bytes of the pictures the message carries itself (`cid:` parts
    /// and `data:` URLs), by resource id, for the document viewer; never
    /// decoded by the engine or Mail (§7.3).
    pub pictures: Vec<(String, Vec<u8>)>,
    /// Each link's destination and its visible text (cut to
    /// [`LINK_TEXT_MAX`] characters), in document order, at most
    /// [`LINKS_MAX`]: the link bar shows both when they disagree (§7.6).
    pub links: Vec<(String, String)>,
}

/// The most links listed with a document, and the visible text kept of each.
pub const LINKS_MAX: usize = 1024;
pub const LINK_TEXT_MAX: usize = 200;

/// The most pictures a document carries, each one's largest size, and all of them together.
pub const PICTURES_MAX: usize = 64;
pub const PICTURE_BYTES_MAX: usize = 16 << 20;
pub const PICTURES_BYTES_MAX: usize = 32 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source { Cid(String), Remote(String), Data(String) }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Use { Image, Background, Other }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub id: String,
    pub source: Source,
    pub used_as: Use,
    pub hidden: bool,
}

impl Resource {
    /// The engine's own rule for what "Load pictures" may fetch (§7.4): it
    /// does not take the jail's word beyond `hidden`, which only ever
    /// removes something from the list.
    pub fn loadable(&self) -> bool {
        matches!(&self.source, Source::Remote(u) if u.starts_with("https://") || u.starts_with("http://"))
            && !self.hidden && self.used_as != Use::Other
    }
}


// ---- the engine's checks ----

/// What the engine accepts back. Mirrors the parser's own limits (mail-parse
/// `Limits`), so an honest jail never trips them.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub short: usize,
    pub addresses: usize,
    pub ids: usize,
    pub parts: usize,
    pub text: usize,
    pub preview: usize,
    pub document: usize,
    pub resources: usize,
    pub url: usize,
    pub attachments: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Caps { short: 1024, addresses: 1000, ids: 1000, parts: 1000, text: 4 << 20, preview: 256,
               document: 16 << 20, resources: 10_000, url: 8192, attachments: 1000 }
    }
}

/// Why a frame was refused. Any of these retires the jail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lie(pub &'static str);

impl std::fmt::Display for Lie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "parse jail sent an invalid frame: {}", self.0) }
}

fn short(s: &str, c: &Caps, what: &'static str) -> Result<(), Lie> {
    if s.len() > c.short || s.chars().any(|ch| ch.is_control() && ch != '\t') { Err(Lie(what)) } else { Ok(()) }
}

fn addresses(list: &[Address], c: &Caps) -> Result<(), Lie> {
    if list.len() > c.addresses { return Err(Lie("too many addresses")) }
    for a in list { short(&a.name, c, "address name")?; short(&a.addr, c, "address")? }
    Ok(())
}

fn check_part_body(body: (u64, u64), raw_len: u64) -> Result<(), Lie> {
    if body.0 > body.1 || body.1 > raw_len {
        return Err(Lie("part outside the message"));
    }
    Ok(())
}

fn ascii_lower_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| x.to_ascii_lowercase() == y)
}

fn check_verified_domain(from: &[Address], domain: &str) -> Result<(), Lie> {
    if domain.is_empty() || domain.starts_with('.') || domain.ends_with('.') {
        return Err(Lie("verified domain is not From's"));
    }
    // Verified means aligned with From: the domain must be From's or its parent.
    let db = domain.as_bytes();
    let aligned = from
        .first()
        .and_then(|a| {
            let ab = a.addr.as_bytes();
            ab.iter().rposition(|&b| b == b'@').map(|at| &ab[at + 1..])
        })
        .is_some_and(|fb| {
            ascii_lower_eq(fb, db)
                || (fb.len() > db.len()
                    && fb[fb.len() - db.len() - 1] == b'.'
                    && ascii_lower_eq(&fb[fb.len() - db.len()..], db))
        });
    if !aligned {
        return Err(Lie("verified domain is not From's"));
    }
    Ok(())
}

fn check_oaep_keys(keys: &[OaepKey]) -> Result<(), Lie> {
    if keys.len() > MY_CERTS_MAX
        || keys.iter().any(|k| {
            k.cert as usize >= MY_CERTS_MAX
                || !matches!(k.key_bytes, 16 | 32)
                || !matches!(k.wrapped.len(), 256 | 384 | 512)
        })
        || keys.windows(2).any(|pair| pair[0].cert >= pair[1].cert)
    {
        return Err(Lie("OAEP wrapped keys"));
    }
    Ok(())
}

fn check_key_for(which: Option<&(u32, Vec<u8>)>) -> Result<(), Lie> {
    if let Some((i, w)) = which {
        if *i as usize >= MY_CERTS_MAX || w.is_empty() || w.len() > WRAPPED_KEY_MAX {
            return Err(Lie("wrapped key"));
        }
    }
    Ok(())
}

fn check_attachment_bytes(bytes_len: usize, text_len: Option<usize>, raw_len: u64) -> Result<(), Lie> {
    if bytes_len as u64 > raw_len {
        return Err(Lie("attachment larger than its message"));
    }
    if text_len.is_some_and(|len| len > ATTACHMENT_TEXT_MAX) {
        return Err(Lie("attachment text too long"));
    }
    Ok(())
}

fn check_scheduling_part(bytes_len: usize, raw_len: u64, scope: Option<&str>) -> Result<(), Lie> {
    if bytes_len > 4 << 20
        || bytes_len as u64 > raw_len
        || scope.is_some_and(|s| s.len() > 1024 || !s.is_ascii() || s.bytes().any(|b| b.is_ascii_control()))
    {
        return Err(Lie("invalid scheduling part"));
    }
    Ok(())
}

fn check_attachment_meta(a: &Attachment, c: &Caps, raw_len: u64, has_part: bool) -> Result<(), Lie> {
    short(&a.name, c, "attachment name")?;
    short(&a.content_type, c, "attachment type")?;
    if a.name.is_empty() || a.name.contains(['/', '\\']) || a.name == ".." {
        return Err(Lie("attachment name with a path"));
    }
    if a.head.len() > ATTACHMENT_HEAD || a.head.len() as u64 > a.size {
        return Err(Lie("attachment head"));
    }
    if a.size > raw_len {
        return Err(Lie("attachment larger than its message"));
    }
    match &a.which {
        Which::Part(_) => {
            if !has_part {
                return Err(Lie("attachment for no part"));
            }
        }
        Which::Unpacked(n) => {
            if *n as usize >= c.attachments {
                return Err(Lie("unpacked index"));
            }
        }
    }
    Ok(())
}

impl Summary {
    /// `raw_len`: the length of the message the engine sent, so part ranges
    /// can be checked against it.
    pub fn check(&self, c: &Caps, raw_len: u64) -> Result<(), Lie> {
        for s in [&self.subject].into_iter().chain(&self.message_id).chain(&self.list_id) { short(s, c, "header")? }
        if self.in_reply_to.len().saturating_add(self.references.len()) > c.ids { return Err(Lie("too many message ids")) }
        for s in self.in_reply_to.iter().chain(&self.references) { short(s, c, "message id")? }
        if self.list_unsubscribe.len() > 8 { return Err(Lie("too many unsubscribe targets")) }
        for u in &self.list_unsubscribe { if u.len() > c.url { return Err(Lie("unsubscribe target")) } }
        for l in [&self.from, &self.reply_to, &self.to, &self.cc, &self.bcc] { addresses(l, c)? }
        if let Some(s) = &self.sender { addresses(std::slice::from_ref(s), c)? }
        if self.parts.len() > c.parts { return Err(Lie("too many parts")) }
        for p in &self.parts {
            short(&p.path, c, "part path")?;
            short(&p.content_type, c, "content type")?;
            if let Some(f) = &p.filename { short(f, c, "filename")?; if f.contains(['/', '\\']) || f == ".." { return Err(Lie("filename with a path")) } }
            if let Some(i) = &p.content_id { short(i, c, "content id")? }
            check_part_body(p.body, raw_len)?;
        }
        if self.text.as_ref().is_some_and(|t| t.len() > c.text) { return Err(Lie("text too long")) }
        if self.preview.len() > c.preview { return Err(Lie("preview too long")) }
        if let SenderCheck::Verified { domain, .. } = &self.sender_check {
            short(domain, c, "verified domain")?;
            check_verified_domain(&self.from, domain)?;
        }
        if let Some(m) = &self.smime {
            if m.issuers.len() > 8 { return Err(Lie("too many issuers")) }
            for i in &m.issuers { short(i, c, "issuer")? }
            match &m.state {
                SmimeState::Valid => {}
                SmimeState::NotTrusted(w) | SmimeState::Invalid(w) => short(w, c, "signature state")?,
                SmimeState::WrongAddress(l) => { if l.len() > 16 { return Err(Lie("too many addresses")) } for a in l { short(a, c, "address")? } }
            }
            match &m.signer {
                Some(s) => {
                    for x in [&s.name, &s.issuer] { short(x, c, "certificate")? }
                    if s.emails.len() > 16 { return Err(Lie("too many certificate addresses")) }
                    for a in &s.emails { short(a, c, "certificate address")? }
                    if s.der.len() > SMIME_CERT_MAX { return Err(Lie("certificate too large")) }
                    use sha2::Digest;
                    if sha2::Sha256::digest(&s.der)[..] != s.sha256[..] { return Err(Lie("certificate hash")) }
                    // Valid means for From: one of the certificate's addresses is From's.
                    let from = self.from.first().map(|a| a.addr.to_ascii_lowercase());
                    if m.state == SmimeState::Valid && !from.is_some_and(|f| s.emails.contains(&f)) { return Err(Lie("signed by a certificate for another address")) }
                }
                None => if !matches!(m.state, SmimeState::Invalid(_)) { return Err(Lie("a signature with no signer")) },
            }
        }
        if let Some(i) = &self.invite {
            for s in [&i.uid, &i.title, &i.location, &i.organizer] { short(s, c, "invitation field")? }
        }
        Ok(())
    }
}

impl Opened {
    pub fn check(&self, c: &Caps, raw_len: u64) -> Result<(), Lie> {
        self.summary.check(c, raw_len)?;
        if let Some(d) = &self.document {
            if d.html.len() > c.document { return Err(Lie("document too large")) }
            if d.resources.len() > c.resources { return Err(Lie("too many resources")) }
            if d.dropped.len() > 256 { return Err(Lie("too many drop reasons")) }
            let mut ids = std::collections::BTreeSet::new();
            for r in &d.resources {
                short(&r.id, c, "resource id")?;
                if !ids.insert(&r.id) { return Err(Lie("resource id used twice")) }
                let u = match &r.source { Source::Cid(s) | Source::Remote(s) => s.len(), Source::Data(s) => s.len().min(c.url) };
                if u > c.url { return Err(Lie("resource url too long")) }
            }
            if d.pictures.len() > PICTURES_MAX { return Err(Lie("too many pictures")) }
            let mut total = 0usize;
            for (id, b) in &d.pictures {
                // Only the message's own pictures: a remote one is fetched by the engine, never handed over.
                let own = d.resources.iter().any(|r| r.id == *id && matches!(r.source, Source::Cid(_) | Source::Data(_)));
                if !own { return Err(Lie("picture for no inline resource")) }
                if b.len() > PICTURE_BYTES_MAX || b.len() as u64 > raw_len { return Err(Lie("picture too large")) }
                total = total.saturating_add(b.len());
            }
            if total > PICTURES_BYTES_MAX { return Err(Lie("pictures too large")) }
            if d.links.len() > LINKS_MAX { return Err(Lie("too many links")) }
            for (href, text) in &d.links {
                if href.len() > c.url { return Err(Lie("link too long")) }
                if text.chars().count() > LINK_TEXT_MAX || text.len() > 4 * LINK_TEXT_MAX { return Err(Lie("link text too long")) }
            }
        }
        if let Some(p) = &self.pgp {
            if let PgpState::Invalid(w) = &p.state { short(w, c, "pgp reason")? }
            if p.fingerprint.as_ref().is_some_and(|f| f.len() > 64 || !f.chars().all(|c| c.is_ascii_hexdigit())) { return Err(Lie("pgp fingerprint")) }
            if p.emails.len() > 16 { return Err(Lie("too many pgp addresses")) }
            for e in &p.emails { short(e, c, "pgp address")? }
            if p.state == PgpState::Valid && !self.summary.from.first().is_some_and(|f| p.emails.iter().any(|e| e.eq_ignore_ascii_case(&f.addr))) { return Err(Lie("pgp signature valid for another address")) }
        }
        if let Some(card) = &self.card {
            if card.fields.len() > CARD_FIELDS_MAX { return Err(Lie("too many card fields")) }
            for v in std::iter::once(&card.title).chain(card.fields.iter().map(|f| &f.1)) {
                if v.len() > CARD_VALUE_MAX || v.trim().is_empty() || v.chars().any(char::is_control) { return Err(Lie("card value")) }
            }
        }
        if self.attachments.len() > c.attachments { return Err(Lie("too many attachments")) }
        for a in &self.attachments {
            let has_part = matches!(&a.which, Which::Part(p) if self.summary.parts.iter().any(|q| q.path == *p));
            check_attachment_meta(a, c, raw_len, has_part)?;
        }
        Ok(())
    }
}

/// Whether the first tag marks a TXT record as DMARC version 1.
pub fn is_dmarc_policy(record: &str) -> bool {
    record.split(';').next().and_then(|tag| tag.split_once('='))
        .is_some_and(|(name, value)| name.trim() == "v" && value.trim() == "DMARC1")
}

/// Strict vs. relaxed DKIM alignment. An empty string denotes a confirmed
/// absence. None means the record does not establish a usable mode.
pub fn dmarc_strict(record: &str) -> Option<bool> {
    if record.is_empty() {
        return Some(false);
    }
    if !is_dmarc_policy(record) {
        return None;
    }
    let mut modes = record.split(';').filter_map(|tag| {
        let (name, value) = tag.split_once('=').unwrap_or((tag, ""));
        (name.trim() == "adkim").then_some(value.trim())
    });
    let strict = match modes.next() {
        Some("s") => true,
        None | Some("r") => false,
        _ => return None,
    };
    modes.next().is_none().then_some(strict)
}

fn dns_label_ok(l: &[u8]) -> bool {
    !l.is_empty() && l.len() <= 63 && l.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Is `name` a lookup the jail may ask for? (`<sel>._domainkey.<domain>` or
/// `_dmarc.<domain>`, each label a DNS label.)
pub fn query_allowed(name: &str) -> bool {
    if name.len() > 253 { return false }
    let mut count = 0usize;
    let mut is_dmarc = false;
    let mut dk_pos: Option<usize> = None;
    for l in name.as_bytes().split(|&b| b == b'.') {
        if !dns_label_ok(l) { return false }
        if count == 0 && l.eq_ignore_ascii_case(b"_dmarc") {
            is_dmarc = true;
        }
        if dk_pos.is_none() && l.eq_ignore_ascii_case(b"_domainkey") {
            dk_pos = Some(count);
        }
        count += 1;
    }
    if is_dmarc {
        return count >= 3;
    }
    dk_pos.is_some_and(|i| i >= 1 && count >= i + 3)
}

impl FromJail {
    /// The engine's check of one frame from a jail. `raw_len` is the length
    /// of the message the frame is about (for `Summary`/`Opened`).
    pub fn check(&self, c: &Caps, raw_len: u64) -> Result<(), Lie> {
        match self {
            FromJail::Query { name, .. } => if query_allowed(name) { Ok(()) } else { Err(Lie("lookup outside _domainkey/_dmarc")) },
            FromJail::Summary { result: Ok(s), .. } => s.check(c, raw_len),
            FromJail::Opened { result: Ok(o), .. } => o.check(c, raw_len),
            FromJail::Autocrypt { addr, key, .. } => {
                short(addr, c, "autocrypt address")?;
                if !addr.contains('@') || key.is_empty() || key.len() > PGP_KEY_MAX { return Err(Lie("autocrypt key")) }
                Ok(())
            }
            FromJail::IndividualUpdate { proposal: Some(p), .. } if p.len() > 4096 => Err(Lie("oversized meeting update")),
            FromJail::SchedulingPart { result: Ok((bytes, scope)), .. } => {
                check_scheduling_part(bytes.len(), raw_len, scope.as_deref())
            }
            FromJail::Attachment { result: Ok(a), .. } => {
                check_attachment_bytes(a.bytes.len(), a.text.as_ref().map(|t| t.len()), raw_len)
            }
            FromJail::KeyFor { which, .. } => check_key_for(which.as_ref()),
            FromJail::KeyForOaep { keys, .. } => check_oaep_keys(keys),
            _ => Ok(()),
        }
    }
}

// ---- framing ----

pub fn write_frame<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let bytes = postcard::to_stdvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if bytes.len() > MAX_FRAME { return Err(io::Error::new(io::ErrorKind::InvalidInput, "frame too large")) }
    w.write_all(&(bytes.len() as u32).to_be_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}

/// `Ok(None)` at a clean end of stream (no partial length).
pub fn read_frame<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut len[got..])?;
        if n == 0 {
            return if got == 0 { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
        }
        got += n;
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME { return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large")) }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    postcard::from_bytes(&buf).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_is_held_to_its_limits() {
        let c = Caps::default();
        let card = |title: &str, n: usize| Opened { card: Some(Card { kind: CardKind::Order, title: title.into(), fields: vec![(CardField::Number, "1".into()); n] }), ..Default::default() };
        assert_eq!(card("Order 1", 3).check(&c, 10), Ok(()));
        assert!(card("Order 1", CARD_FIELDS_MAX + 1).check(&c, 10).is_err());
        assert!(card("", 1).check(&c, 10).is_err());
        assert!(card("Order\n1", 1).check(&c, 10).is_err());
        assert!(card(&"x".repeat(CARD_VALUE_MAX + 1), 1).check(&c, 10).is_err());
    }

    #[test]
    fn pictures_are_only_the_message_s_own() {
        let res = |id: &str, source: Source| Resource { id: id.into(), source, used_as: Use::Image, hidden: false };
        let mut o = Opened {
            summary: Summary::default(),
            document: Some(Document {
                html: String::new(),
                resources: vec![res("mail-res:0", Source::Cid("a@b".into())), res("mail-res:1", Source::Remote("https://x.example/p.png".into()))],
                dropped: vec![],
                pictures: vec![("mail-res:0".into(), vec![1; 10])],
                links: vec![],
            }),
            attachments: vec![],
            card: None,
            pgp: None,
            pgp_encrypted: false,
        };
        let c = Caps::default();
        assert_eq!(o.check(&c, 100), Ok(()));
        // A remote picture is the engine's to fetch, never the jail's to hand over.
        o.document.as_mut().unwrap().pictures = vec![("mail-res:1".into(), vec![1; 10])];
        assert_eq!(o.check(&c, 100), Err(Lie("picture for no inline resource")));
        o.document.as_mut().unwrap().pictures = vec![("mail-res:9".into(), vec![1; 10])];
        assert!(o.check(&c, 100).is_err());
        o.document.as_mut().unwrap().pictures = vec![("mail-res:0".into(), vec![1; 101])];
        assert_eq!(o.check(&c, 100), Err(Lie("picture too large")));
    }

    #[test]
    fn verified_domain_cannot_be_empty_or_dot_edged() {
        let c = Caps::default();
        let make = |addr: &str, domain: &str| Summary {
            from: vec![Address { name: String::new(), addr: addr.into(), name_looks_like_address: false }],
            sender_check: SenderCheck::Verified { domain: domain.into(), by_provider: false },
            ..Default::default()
        };
        assert!(make("user@", "").check(&c, 100).is_err());
        assert!(make("user@example.com.", "").check(&c, 100).is_err());
        assert!(make("user@example.com..", ".").check(&c, 100).is_err());
        assert!(make("user@a..example.com", ".example.com").check(&c, 100).is_err());
        assert_eq!(make("user@sub.example.com", "example.com").check(&c, 100), Ok(()));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_query_allowed_label_and_length_caps() {
        let ch: u8 = kani::any();
        let expected = ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_';
        assert_eq!(dns_label_ok(&[ch]), expected);
        assert!(!dns_label_ok(&[]));

        let over = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(over.len(), 254);
        assert!(!query_allowed(over));

        let kind: u8 = kani::any();
        kani::assume(kind < 6);
        match kind {
            0 => { assert!(!query_allowed("")); }
            1 => { assert!(!query_allowed("_dmarc.tld")); }
            2 => { assert!(!query_allowed("_domainkey.x.tld")); }
            3 => { assert!(!query_allowed("s._domainkey.tld")); }
            4 => { assert!(query_allowed("_dmarc.x.tld")); }
            _ => { assert!(query_allowed("s._domainkey.x.tld")); }
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_dns_budget_caps() {
        let mut budget = DnsBudget::default();
        for _ in 0..MAX_DMARC_QUERIES_PER_MESSAGE {
            assert!(budget.take("_dmarc.a"));
        }
        assert!(!budget.take("_dmarc.a"));
        for _ in 0..MAX_DKIM_QUERIES_PER_MESSAGE {
            assert!(budget.take("s.a"));
        }
        assert!(!budget.take("s.a"));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_part_and_attachment_bounds() {
        let raw_len: u64 = kani::any();
        let p0: u64 = kani::any();
        let p1: u64 = kani::any();
        let part_ok = check_part_body((p0, p1), raw_len).is_ok();
        assert_eq!(part_ok, p0 <= p1 && p1 <= raw_len);

        let bytes_len: usize = kani::any();
        let has_text: bool = kani::any();
        let text_len: usize = kani::any();
        let att_ok = check_attachment_bytes(bytes_len, has_text.then_some(text_len), raw_len).is_ok();
        assert_eq!(
            att_ok,
            bytes_len as u64 <= raw_len && (!has_text || text_len <= ATTACHMENT_TEXT_MAX)
        );

        let sched_bytes: usize = kani::any();
        let sched_ok = check_scheduling_part(sched_bytes, raw_len, Some("1.2")).is_ok();
        assert_eq!(sched_ok, sched_bytes <= (4 << 20) && sched_bytes as u64 <= raw_len);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_key_for_and_oaep_caps() {
        let cert: u32 = kani::any();
        let wlen: usize = kani::any();
        kani::assume(wlen <= 4);
        let kf = check_key_for(Some(&(cert, vec![0u8; wlen])));
        assert_eq!(kf.is_ok(), (cert as usize) < MY_CERTS_MAX && wlen > 0);

        let c0: u32 = kani::any();
        let c1: u32 = kani::any();
        let kb0: u8 = kani::any();
        let kb1: u8 = kani::any();
        let oaep = check_oaep_keys(&[
            OaepKey { cert: c0, key_bytes: kb0, wrapped: vec![0u8; 256] },
            OaepKey { cert: c1, key_bytes: kb1, wrapped: vec![0u8; 256] },
        ]);
        assert_eq!(
            oaep.is_ok(),
            c0 < c1 && (c1 as usize) < MY_CERTS_MAX && matches!(kb0, 16 | 32) && matches!(kb1, 16 | 32)
        );
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_verified_domain_fail_closed() {
        let addr_empty: bool = kani::any();
        let addr = if addr_empty { "u@" } else { "u@x.y" };
        let from = [Address { name: String::new(), addr: addr.into(), name_looks_like_address: false }];
        let domain_kind: u8 = kani::any();
        kani::assume(domain_kind < 4);
        let domain = match domain_kind {
            0 => "",
            1 => ".",
            2 => ".y",
            _ => "x.y",
        };
        let ok = check_verified_domain(&from, domain).is_ok();
        assert_eq!(ok, !addr_empty && domain_kind == 3);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_read_frame_rejects_oversized() {
        let raw: [u8; 4] = kani::any();
        let len = u32::from_be_bytes(raw) as usize;
        kani::assume(len > MAX_FRAME);
        let mut r = &raw[..];
        let res: io::Result<Option<u32>> = read_frame(&mut r);
        assert!(res.is_err());
    }
}
