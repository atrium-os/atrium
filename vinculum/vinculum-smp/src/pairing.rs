//! LE Secure Connections pairing, initiator (central) side, sans-I/O
//! (Core 6.0 Vol 3 Part H §2.3, §3).
//!
//! Vinculum connects out to keyboards, mice and headphones, so it is the
//! initiator. Legacy pairing is refused (spec §7, decision 5): a responder
//! without the SC flag fails with Authentication Requirements. The key size
//! must be 16 (KNOB). Every method, Just Works included, waits for the
//! user's confirmation in the trusted UI before keys are made (§7).

use crate::crypto::{f4, f5, f6, g2, KeyPair};
use crate::pdu::{self, SmpChild};
use pdl_runtime::Packet;
use zeroize::Zeroize;

/// The SMP timeout (§3.4): 30 s without progress ends the pairing.
pub const SMP_TIMEOUT_MS: u64 = 30_000;

pub mod auth {
    pub const BONDING: u8 = 0x01;
    pub const MITM: u8 = 0x04;
    pub const SC: u8 = 0x08;
    pub const KEYPRESS: u8 = 0x10;
    pub const CT2: u8 = 0x20;
}

pub mod dist {
    pub const ENC_KEY: u8 = 0x01;
    pub const ID_KEY: u8 = 0x02;
    pub const SIGN_KEY: u8 = 0x04;
    pub const LINK_KEY: u8 = 0x08;
}

/// Pairing Failed reason codes (§3.5.5).
pub mod reason {
    pub const PASSKEY_ENTRY_FAILED: u8 = 0x01;
    pub const AUTHENTICATION_REQUIREMENTS: u8 = 0x03;
    pub const CONFIRM_VALUE_FAILED: u8 = 0x04;
    pub const PAIRING_NOT_SUPPORTED: u8 = 0x05;
    pub const ENCRYPTION_KEY_SIZE: u8 = 0x06;
    pub const UNSPECIFIED_REASON: u8 = 0x08;
    pub const INVALID_PARAMETERS: u8 = 0x0A;
    pub const DHKEY_CHECK_FAILED: u8 = 0x0B;
    pub const NUMERIC_COMPARISON_FAILED: u8 = 0x0C;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IoCap {
    DisplayOnly = 0,
    DisplayYesNo = 1,
    KeyboardOnly = 2,
    NoInputNoOutput = 3,
    KeyboardDisplay = 4,
}

impl IoCap {
    fn from_u8(v: u8) -> Option<IoCap> {
        Some(match v {
            0 => IoCap::DisplayOnly,
            1 => IoCap::DisplayYesNo,
            2 => IoCap::KeyboardOnly,
            3 => IoCap::NoInputNoOutput,
            4 => IoCap::KeyboardDisplay,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    JustWorks,
    NumericComparison,
    /// We show a passkey; the peer types it.
    PasskeyWeDisplay,
    /// The peer shows a passkey (or both type one); we enter it.
    PasskeyWeEnter,
}

impl Method {
    /// Whether the method protects against a man in the middle.
    pub fn authenticated(self) -> bool {
        self != Method::JustWorks
    }
}

/// The SC association model (§2.3.5.1, Table 2.8), initiator's view.
pub fn method(initiator: IoCap, responder: IoCap, mitm: bool) -> Method {
    use IoCap::*;
    use Method::*;
    if !mitm {
        return JustWorks;
    }
    match (initiator, responder) {
        (NoInputNoOutput, _) | (_, NoInputNoOutput) => JustWorks,
        (DisplayOnly, DisplayOnly) | (DisplayOnly, DisplayYesNo) | (DisplayYesNo, DisplayOnly) => JustWorks,
        (DisplayOnly, KeyboardOnly) | (DisplayOnly, KeyboardDisplay) => PasskeyWeDisplay,
        (DisplayYesNo, DisplayYesNo) | (DisplayYesNo, KeyboardDisplay) => NumericComparison,
        (DisplayYesNo, KeyboardOnly) => PasskeyWeDisplay,
        (KeyboardOnly, _) => PasskeyWeEnter,
        (KeyboardDisplay, DisplayOnly) => PasskeyWeEnter,
        (KeyboardDisplay, DisplayYesNo) | (KeyboardDisplay, KeyboardDisplay) => NumericComparison,
        (KeyboardDisplay, KeyboardOnly) => PasskeyWeDisplay,
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub io_cap: IoCap,
    /// Our IRK and identity address, distributed when the peer asks.
    pub local_irk: [u8; 16],
    /// Identity address type (0 public, 1 random static) and address
    /// (little-endian).
    pub local_identity: (u8, [u8; 6]),
}

/// The keys and their strength, once pairing completes.
#[derive(Clone, PartialEq, Eq)]
pub struct Bond {
    pub ltk: [u8; 16],
    pub key_size: u8,
    pub secure_connections: bool,
    pub authenticated: bool,
    pub method: Method,
    pub peer_irk: Option<[u8; 16]>,
    /// Peer identity address type and address (little-endian).
    pub peer_identity: Option<(u8, [u8; 6])>,
}

impl std::fmt::Debug for Bond {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bond")
            .field("ltk", &"<redacted>")
            .field("key_size", &self.key_size)
            .field("secure_connections", &self.secure_connections)
            .field("authenticated", &self.authenticated)
            .field("method", &self.method)
            .field("peer_irk", &self.peer_irk.map(|_| "<redacted>"))
            .field("peer_identity", &self.peer_identity)
            .finish()
    }
}

impl Drop for Bond {
    fn drop(&mut self) {
        self.ltk.zeroize();
        if let Some(k) = self.peer_irk.as_mut() {
            k.zeroize();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Send this SMP PDU on the SMP fixed channel (CID 0x0006).
    Send(Vec<u8>),
    /// Ask the user to confirm pairing. `number` is the six digits to compare
    /// for numeric comparison, None for Just Works.
    Confirm { number: Option<u32> },
    /// Show this passkey to the user; the peer types it.
    Display { passkey: u32 },
    /// Ask the user for the passkey the peer shows.
    EnterPasskey,
    /// Start LE encryption with this key (LE_Start_Encryption, EDIV 0,
    /// Rand 0); report the result with [`Initiator::encrypted`].
    StartEncryption { ltk: [u8; 16] },
    Done(Box<Bond>),
    Failed { reason: u8, why: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    WaitResponse,
    WaitPublicKey,
    /// Passkey: waiting for the user's passkey before round 0.
    WaitPasskey,
    WaitConfirm,
    WaitRandom,
    WaitUser,
    WaitDhKeyCheck,
    WaitEncryption,
    WaitIdInfo,
    WaitIdAddr,
    Done,
    Failed,
}

pub struct Initiator {
    cfg: Config,
    state: State,
    a: [u8; 7],
    b: [u8; 7],
    preq: [u8; 6],
    pres: [u8; 6],
    keys: KeyPair,
    pkb: [u8; 64],
    dhkey: [u8; 32],
    na: [u8; 16],
    nb: [u8; 16],
    cb: [u8; 16],
    method: Method,
    passkey: u32,
    round: u8,
    mackey: [u8; 16],
    ltk: [u8; 16],
    resp_dist: u8,
    init_dist: u8,
    peer_irk: Option<[u8; 16]>,
    peer_identity: Option<(u8, [u8; 6])>,
    deadline: u64,
}

impl std::fmt::Debug for Initiator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Initiator").field("state", &self.state).field("method", &self.method).finish_non_exhaustive()
    }
}

impl Drop for Initiator {
    fn drop(&mut self) {
        self.dhkey.zeroize();
        self.mackey.zeroize();
        self.ltk.zeroize();
        self.na.zeroize();
        self.nb.zeroize();
        self.passkey.zeroize();
    }
}

fn random16() -> [u8; 16] {
    use rand_core::RngCore;
    let mut r = [0u8; 16];
    rand_core::OsRng.fill_bytes(&mut r);
    r
}

fn random_passkey() -> u32 {
    use rand_core::RngCore;
    // Rejection sampling for an unbiased 0..=999999.
    loop {
        let v = rand_core::OsRng.next_u32() & 0x000F_FFFF; // < 1_048_576
        if v < 1_000_000 {
            return v;
        }
    }
}

fn encode<P>(p: P) -> Vec<u8>
where
    P: TryInto<pdu::Smp>,
    P::Error: std::fmt::Debug,
{
    let s: pdu::Smp = p.try_into().expect("smp encode");
    s.encode_to_vec().expect("smp encode")
}

fn x_of(pk: &[u8; 64]) -> [u8; 32] {
    pk[..32].try_into().unwrap()
}

impl Initiator {
    /// Starts pairing. `a` is our address (6 bytes little-endian + type),
    /// `b` the peer's, as used on this connection.
    pub fn start(cfg: Config, a: [u8; 7], b: [u8; 7], now_ms: u64) -> (Initiator, Vec<Action>) {
        let preq = [
            cfg.io_cap as u8,
            0, // no OOB data
            auth::BONDING | auth::MITM | auth::SC | auth::CT2,
            16,
            dist::ID_KEY,
            dist::ID_KEY,
        ];
        let req = pdu::PairingRequest {
            io_capability: preq[0],
            oob_data_flag: preq[1],
            auth_req: preq[2],
            maximum_encryption_key_size: preq[3],
            initiator_key_distribution: preq[4],
            responder_key_distribution: preq[5],
        };
        let me = Initiator {
            cfg,
            state: State::WaitResponse,
            a,
            b,
            preq,
            pres: [0; 6],
            keys: KeyPair::generate(),
            pkb: [0; 64],
            dhkey: [0; 32],
            na: [0; 16],
            nb: [0; 16],
            cb: [0; 16],
            method: Method::JustWorks,
            passkey: 0,
            round: 0,
            mackey: [0; 16],
            ltk: [0; 16],
            resp_dist: 0,
            init_dist: 0,
            peer_irk: None,
            peer_identity: None,
            deadline: now_ms.saturating_add(SMP_TIMEOUT_MS),
        };
        (me, vec![Action::Send(encode(req))])
    }

    pub fn method(&self) -> Method {
        self.method
    }

    pub fn deadline(&self) -> Option<u64> {
        (!matches!(self.state, State::Done | State::Failed)).then_some(self.deadline)
    }

    pub fn finished(&self) -> bool {
        matches!(self.state, State::Done | State::Failed)
    }

    pub fn tick(&mut self, now_ms: u64) -> Vec<Action> {
        if !self.finished() && now_ms >= self.deadline {
            self.state = State::Failed;
            // §3.4: on timeout no PDU is sent; the link needs a new
            // connection before SMP can run again.
            return vec![Action::Failed { reason: reason::UNSPECIFIED_REASON, why: "SMP timeout" }];
        }
        vec![]
    }

    fn fail(&mut self, r: u8, why: &'static str) -> Vec<Action> {
        self.state = State::Failed;
        vec![Action::Send(encode(pdu::PairingFailed { reason: r })), Action::Failed { reason: r, why }]
    }

    /// An SMP PDU from the peer.
    pub fn on_pdu(&mut self, bytes: &[u8], now_ms: u64) -> Vec<Action> {
        if self.finished() {
            return vec![];
        }
        let Ok(smp) = pdu::Smp::decode_full(bytes) else {
            return self.fail(reason::INVALID_PARAMETERS, "malformed SMP PDU");
        };
        let Ok(child) = smp.specialize() else {
            return self.fail(reason::INVALID_PARAMETERS, "malformed SMP PDU");
        };
        if let SmpChild::PairingFailed(f) = child {
            self.state = State::Failed;
            return vec![Action::Failed { reason: f.reason, why: "peer failed the pairing" }];
        }
        self.deadline = now_ms.saturating_add(SMP_TIMEOUT_MS);
        match (self.state, child) {
            (State::WaitResponse, SmpChild::PairingResponse(r)) => self.on_response(r),
            (State::WaitPublicKey, SmpChild::PairingPublicKey(p)) => self.on_public_key(p),
            (State::WaitConfirm, SmpChild::PairingConfirm(c)) => self.on_confirm(c),
            (State::WaitRandom, SmpChild::PairingRandom(r)) => self.on_random(r),
            (State::WaitDhKeyCheck, SmpChild::PairingDhKeyCheck(c)) => self.on_dhkey_check(c),
            (State::WaitIdInfo, SmpChild::IdentityInformation(i)) => {
                self.peer_irk = Some(i.identity_resolving_key);
                self.state = State::WaitIdAddr;
                vec![]
            }
            (State::WaitIdAddr, SmpChild::IdentityAddressInformation(i)) => {
                if i.addr_type > 1 {
                    return self.fail(reason::INVALID_PARAMETERS, "bad identity address type");
                }
                self.peer_identity = Some((i.addr_type, i.bd_addr));
                self.distribute_ours()
            }
            // Keypress notifications are informational.
            (_, SmpChild::PairingKeypressNotification(_)) => vec![],
            // A peripheral asking for security mid-pairing: ignore.
            (_, SmpChild::SecurityRequest(_)) => vec![],
            _ => self.fail(reason::UNSPECIFIED_REASON, "unexpected SMP PDU"),
        }
    }

    fn on_response(&mut self, r: pdu::PairingResponse) -> Vec<Action> {
        let Some(resp_io) = IoCap::from_u8(r.io_capability) else {
            return self.fail(reason::INVALID_PARAMETERS, "bad IO capability");
        };
        if r.auth_req & auth::SC == 0 {
            return self.fail(reason::AUTHENTICATION_REQUIREMENTS, "peer offers only legacy pairing");
        }
        if r.maximum_encryption_key_size != 16 {
            return self.fail(reason::ENCRYPTION_KEY_SIZE, "peer key size under 16 bytes");
        }
        self.pres = [
            r.io_capability,
            r.oob_data_flag,
            r.auth_req,
            r.maximum_encryption_key_size,
            r.initiator_key_distribution,
            r.responder_key_distribution,
        ];
        // Distribution is what both asked for; LinkKey and EncKey are not
        // used in SC (the LTK is derived), SignKey we don't use.
        self.init_dist = self.preq[4] & r.initiator_key_distribution & dist::ID_KEY;
        self.resp_dist = self.preq[5] & r.responder_key_distribution & dist::ID_KEY;
        let mitm = (self.preq[2] | r.auth_req) & auth::MITM != 0;
        self.method = method(self.cfg.io_cap, resp_io, mitm);
        self.state = State::WaitPublicKey;
        let pk = self.keys.public;
        vec![Action::Send(encode(pdu::PairingPublicKey {
            public_key_x: pk[..32].try_into().unwrap(),
            public_key_y: pk[32..].try_into().unwrap(),
        }))]
    }

    fn on_public_key(&mut self, p: pdu::PairingPublicKey) -> Vec<Action> {
        let mut pkb = [0u8; 64];
        pkb[..32].copy_from_slice(&p.public_key_x);
        pkb[32..].copy_from_slice(&p.public_key_y);
        match self.keys.dhkey(&pkb) {
            Ok(d) => self.dhkey = d,
            Err(_) => return self.fail(reason::DHKEY_CHECK_FAILED, "invalid or reflected public key"),
        }
        self.pkb = pkb;
        match self.method {
            Method::JustWorks | Method::NumericComparison => {
                self.state = State::WaitConfirm;
                vec![]
            }
            Method::PasskeyWeDisplay => {
                self.passkey = random_passkey();
                let mut v = vec![Action::Display { passkey: self.passkey }];
                v.extend(self.passkey_round());
                v
            }
            Method::PasskeyWeEnter => {
                self.state = State::WaitPasskey;
                vec![Action::EnterPasskey]
            }
        }
    }

    /// The user's answer to [`Action::EnterPasskey`]; None cancels.
    pub fn passkey_entered(&mut self, passkey: Option<u32>) -> Vec<Action> {
        if self.state != State::WaitPasskey {
            return vec![];
        }
        match passkey {
            Some(p) if p <= 999_999 => {
                self.passkey = p;
                self.passkey_round()
            }
            _ => self.fail(reason::PASSKEY_ENTRY_FAILED, "user cancelled passkey entry"),
        }
    }

    /// Passkey round `self.round`: send Cai.
    fn passkey_round(&mut self) -> Vec<Action> {
        self.na = random16();
        let bit = ((self.passkey >> self.round) & 1) as u8;
        let ca = f4(&x_of(&self.keys.public), &x_of(&self.pkb), &self.na, 0x80 | bit);
        self.state = State::WaitConfirm;
        vec![Action::Send(encode(pdu::PairingConfirm { confirm_value: ca }))]
    }

    fn passkey_mode(&self) -> bool {
        matches!(self.method, Method::PasskeyWeDisplay | Method::PasskeyWeEnter)
    }

    fn on_confirm(&mut self, c: pdu::PairingConfirm) -> Vec<Action> {
        self.cb = c.confirm_value;
        if !self.passkey_mode() {
            self.na = random16();
        }
        self.state = State::WaitRandom;
        vec![Action::Send(encode(pdu::PairingRandom { random_value: self.na }))]
    }

    fn on_random(&mut self, r: pdu::PairingRandom) -> Vec<Action> {
        self.nb = r.random_value;
        let pka_x = x_of(&self.keys.public);
        let pkb_x = x_of(&self.pkb);
        if self.passkey_mode() {
            let bit = ((self.passkey >> self.round) & 1) as u8;
            if f4(&pkb_x, &pka_x, &self.nb, 0x80 | bit) != self.cb {
                return self.fail(reason::CONFIRM_VALUE_FAILED, "passkey confirm mismatch");
            }
            self.round += 1;
            if self.round < 20 {
                return self.passkey_round();
            }
            // After 20 rounds the last Na/Nb feed f5/f6; the user already
            // acted (typed or saw the passkey).
            return self.stage2();
        }
        if f4(&pkb_x, &pka_x, &self.nb, 0) != self.cb {
            return self.fail(reason::CONFIRM_VALUE_FAILED, "confirm value mismatch");
        }
        self.state = State::WaitUser;
        let number = (self.method == Method::NumericComparison).then(|| g2(&pka_x, &pkb_x, &self.na, &self.nb) % 1_000_000);
        vec![Action::Confirm { number }]
    }

    /// The user's answer to [`Action::Confirm`].
    pub fn confirmed(&mut self, yes: bool) -> Vec<Action> {
        if self.state != State::WaitUser {
            return vec![];
        }
        if !yes {
            let r = if self.method == Method::NumericComparison { reason::NUMERIC_COMPARISON_FAILED } else { reason::UNSPECIFIED_REASON };
            return self.fail(r, "user declined");
        }
        self.stage2()
    }

    fn r(&self) -> [u8; 16] {
        let mut r = [0u8; 16];
        if self.passkey_mode() {
            r[..4].copy_from_slice(&self.passkey.to_le_bytes());
        }
        r
    }

    fn stage2(&mut self) -> Vec<Action> {
        let (mackey, ltk) = f5(&self.dhkey, &self.na, &self.nb, &self.a, &self.b);
        self.mackey = mackey;
        self.ltk = ltk;
        let io_a: [u8; 3] = self.preq[..3].try_into().unwrap();
        let ea = f6(&self.mackey, &self.na, &self.nb, &self.r(), &io_a, &self.a, &self.b);
        self.state = State::WaitDhKeyCheck;
        vec![Action::Send(encode(pdu::PairingDhKeyCheck { dhkey_check: ea }))]
    }

    fn on_dhkey_check(&mut self, c: pdu::PairingDhKeyCheck) -> Vec<Action> {
        let io_b: [u8; 3] = self.pres[..3].try_into().unwrap();
        let eb = f6(&self.mackey, &self.nb, &self.na, &self.r(), &io_b, &self.b, &self.a);
        if eb != c.dhkey_check {
            return self.fail(reason::DHKEY_CHECK_FAILED, "DHKey check mismatch");
        }
        self.state = State::WaitEncryption;
        vec![Action::StartEncryption { ltk: self.ltk }]
    }

    /// The link's encryption result after [`Action::StartEncryption`]
    /// (Encryption Change), with the controller's key size.
    pub fn encrypted(&mut self, ok: bool, key_size: u8) -> Vec<Action> {
        if self.state != State::WaitEncryption {
            return vec![];
        }
        if !ok {
            self.state = State::Failed;
            return vec![Action::Failed { reason: reason::UNSPECIFIED_REASON, why: "encryption failed" }];
        }
        if key_size != 16 {
            return self.fail(reason::ENCRYPTION_KEY_SIZE, "encrypted with a key under 16 bytes");
        }
        if self.resp_dist & dist::ID_KEY != 0 {
            self.state = State::WaitIdInfo;
            return vec![];
        }
        self.distribute_ours()
    }

    fn distribute_ours(&mut self) -> Vec<Action> {
        let mut v = Vec::new();
        if self.init_dist & dist::ID_KEY != 0 {
            v.push(Action::Send(encode(pdu::IdentityInformation { identity_resolving_key: self.cfg.local_irk })));
            v.push(Action::Send(encode(pdu::IdentityAddressInformation {
                addr_type: self.cfg.local_identity.0,
                bd_addr: self.cfg.local_identity.1,
            })));
        }
        self.state = State::Done;
        v.push(Action::Done(Box::new(Bond {
            ltk: self.ltk,
            key_size: 16,
            secure_connections: true,
            authenticated: self.method.authenticated(),
            method: self.method,
            peer_irk: self.peer_irk,
            peer_identity: self.peer_identity,
        })));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_saturates_near_u64_max() {
        let cfg = Config {
            io_cap: IoCap::KeyboardDisplay,
            local_irk: [0x11; 16],
            local_identity: (0, [1, 2, 3, 4, 5, 6]),
        };
        let (mut ini, _) = Initiator::start(cfg, [0; 7], [1; 7], u64::MAX - 10);
        assert_eq!(ini.deadline(), Some(u64::MAX));
        assert!(ini.on_pdu(&[0x0E, 0x00], u64::MAX - 5).is_empty());
        assert_eq!(ini.deadline(), Some(u64::MAX));
    }

    #[test]
    fn rejects_all_non_16_key_sizes_including_7_to_15_and_over_16() {
        let cfg = Config {
            io_cap: IoCap::NoInputNoOutput,
            local_irk: [0x22; 16],
            local_identity: (0, [1, 2, 3, 4, 5, 6]),
        };
        for ks in (0u8..=255).filter(|&k| k != 16) {
            let mut ini = Initiator {
                cfg: cfg.clone(),
                state: State::WaitResponse,
                a: [0; 7],
                b: [1; 7],
                preq: [IoCap::NoInputNoOutput as u8, 0, auth::BONDING | auth::MITM | auth::SC | auth::CT2, 16, dist::ID_KEY, dist::ID_KEY],
                pres: [0; 6],
                keys: KeyPair::empty_for_kani([0x33; 64]),
                pkb: [0; 64],
                dhkey: [0; 32],
                na: [0; 16],
                nb: [0; 16],
                cb: [0; 16],
                method: Method::JustWorks,
                passkey: 0,
                round: 0,
                mackey: [0; 16],
                ltk: [0; 16],
                resp_dist: 0,
                init_dist: 0,
                peer_irk: None,
                peer_identity: None,
                deadline: SMP_TIMEOUT_MS,
            };
            let rsp = [0x02, IoCap::NoInputNoOutput as u8, 0, auth::SC, ks, 0, 0];
            let acts = ini.on_pdu(&rsp, 1);
            assert!(ini.finished());
            assert!(matches!(
                acts.as_slice(),
                [Action::Send(_), Action::Failed { reason: reason::ENCRYPTION_KEY_SIZE, .. }]
            ));
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn test_cfg(io_cap: IoCap) -> Config {
        Config {
            io_cap,
            local_irk: [0x55; 16],
            local_identity: (0, [1, 2, 3, 4, 5, 6]),
        }
    }

    fn any_iocap() -> IoCap {
        let idx: u8 = kani::any();
        kani::assume(idx <= 4);
        IoCap::from_u8(idx).unwrap()
    }

    fn init_in_state(state: State, method: Method, io_cap: IoCap) -> Initiator {
        let preq = [io_cap as u8, 0, auth::BONDING | auth::MITM | auth::SC | auth::CT2, 16, dist::ID_KEY, dist::ID_KEY];
        Initiator {
            cfg: test_cfg(io_cap),
            state,
            a: [0x11; 7],
            b: [0x22; 7],
            preq,
            pres: [IoCap::NoInputNoOutput as u8, 0, auth::SC, 16, dist::ID_KEY, dist::ID_KEY],
            keys: KeyPair::empty_for_kani([0x33; 64]),
            pkb: [0x44; 64],
            dhkey: [0x55; 32],
            na: [0x66; 16],
            nb: [0x77; 16],
            cb: [0x88; 16],
            method,
            passkey: 123_456,
            round: 0,
            mackey: [0x99; 16],
            ltk: [0xAA; 16],
            resp_dist: 0,
            init_dist: 0,
            peer_irk: None,
            peer_identity: None,
            deadline: SMP_TIMEOUT_MS,
        }
    }

    #[kani::proof]
    #[kani::unwind(1)]
    fn prove_iocap_and_method_invariants() {
        let raw_io: u8 = kani::any();
        match IoCap::from_u8(raw_io) {
            Some(io) => {
                assert!((io as u8) <= 4 && io as u8 == raw_io);
            }
            None => {
                assert!(raw_io > 4);
            }
        }

        let init_io = any_iocap();
        let resp_io = any_iocap();
        let mitm: bool = kani::any();
        let m = method(init_io, resp_io, mitm);
        if !mitm || init_io == IoCap::NoInputNoOutput || resp_io == IoCap::NoInputNoOutput {
            assert_eq!(m, Method::JustWorks);
        }
        assert_eq!(m.authenticated(), m != Method::JustWorks);
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn prove_smp_decode_arbitrary_bytes_no_panic() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];

        match pdu::Smp::decode_full(slice) {
            Ok(smp) => {
                assert!(len >= 1);
                assert!((1..=14).contains(&u8::from(smp.code)));
                assert_eq!(smp.payload.len(), len - 1);
            }
            Err(_) => {
                assert!(len == 0 || !(1..=14).contains(&buf[0]));
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_smp_short_pdu_roundtrip() {
        let code_idx: usize = kani::any();
        kani::assume(code_idx < 6);
        let buf: [u8; 8] = kani::any();
        let out = match code_idx {
            0 => {
                let mut raw = buf;
                raw[0] = 0x01;
                let p = pdu::PairingRequest::decode_full(&raw[..7]).expect("valid request");
                let enc = encode(p);
                assert_eq!(enc.as_slice(), &raw[..7]);
                enc
            }
            1 => {
                let mut raw = buf;
                raw[0] = 0x02;
                let p = pdu::PairingResponse::decode_full(&raw[..7]).expect("valid response");
                let enc = encode(p);
                assert_eq!(enc.as_slice(), &raw[..7]);
                enc
            }
            2 => {
                let mut raw = buf;
                raw[0] = 0x05;
                let p = pdu::PairingFailed::decode_full(&raw[..2]).expect("valid failed");
                let enc = encode(p);
                assert_eq!(enc.as_slice(), &raw[..2]);
                enc
            }
            3 => {
                let mut raw = buf;
                raw[0] = 0x09;
                let p = pdu::IdentityAddressInformation::decode_full(&raw[..8]).expect("valid id addr");
                let enc = encode(p);
                assert_eq!(enc.as_slice(), &raw[..8]);
                enc
            }
            4 => {
                let mut raw = buf;
                raw[0] = 0x0B;
                let p = pdu::SecurityRequest::decode_full(&raw[..2]).expect("valid sec req");
                let enc = encode(p);
                assert_eq!(enc.as_slice(), &raw[..2]);
                enc
            }
            _ => {
                let mut raw = buf;
                raw[0] = 0x0E;
                let p = pdu::PairingKeypressNotification::decode_full(&raw[..2]).expect("valid keypress");
                let enc = encode(p);
                assert_eq!(enc.as_slice(), &raw[..2]);
                enc
            }
        };
        std::mem::forget(out);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_smp_confirm_random_dhcheck_roundtrip() {
        let code_idx: usize = kani::any();
        kani::assume(code_idx < 3);
        let mut buf: [u8; 17] = kani::any();
        let out = match code_idx {
            0 => {
                buf[0] = 0x03;
                let p = pdu::PairingConfirm::decode_full(&buf).expect("valid confirm");
                encode(p)
            }
            1 => {
                buf[0] = 0x04;
                let p = pdu::PairingRandom::decode_full(&buf).expect("valid random");
                encode(p)
            }
            _ => {
                buf[0] = 0x0D;
                let p = pdu::PairingDhKeyCheck::decode_full(&buf).expect("valid dhkey check");
                encode(p)
            }
        };
        assert_eq!(out.as_slice(), &buf);
        std::mem::forget(out);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_smp_key_info_roundtrip() {
        let code_idx: usize = kani::any();
        kani::assume(code_idx < 3);
        let mut buf: [u8; 17] = kani::any();
        let out = match code_idx {
            0 => {
                buf[0] = 0x06;
                let p = pdu::EncryptionInformation::decode_full(&buf).expect("valid enc info");
                encode(p)
            }
            1 => {
                buf[0] = 0x08;
                let p = pdu::IdentityInformation::decode_full(&buf).expect("valid id info");
                encode(p)
            }
            _ => {
                buf[0] = 0x0A;
                let p = pdu::SigningInformation::decode_full(&buf).expect("valid sign info");
                encode(p)
            }
        };
        assert_eq!(out.as_slice(), &buf);
        std::mem::forget(out);
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn prove_smp_public_key_decode() {
        let mut buf: [u8; 65] = kani::any();
        buf[0] = 0x0C;
        let pk = pdu::PairingPublicKey::decode_full(&buf).expect("exact 65-byte public key");
        assert_eq!(pk.public_key_x, buf[1..33]);
        assert_eq!(pk.public_key_y, buf[33..65]);
        std::mem::forget(pk);
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn prove_smp_public_key_encode() {
        let pk = pdu::PairingPublicKey {
            public_key_x: kani::any(),
            public_key_y: kani::any(),
        };
        let out = encode(pk.clone());
        assert_eq!(out.len(), 65);
        assert_eq!(out[0], 0x0C);
        assert_eq!(out[1..33], pk.public_key_x);
        assert_eq!(out[33..65], pk.public_key_y);
        std::mem::forget(out);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_pairing_response_key_size_and_sc_fail_closed() {
        let io_cap = any_iocap();
        let mut ini = init_in_state(State::WaitResponse, Method::JustWorks, io_cap);

        let resp_io: u8 = kani::any();
        let oob: u8 = kani::any();
        let auth_req: u8 = kani::any();
        let key_size: u8 = kani::any();
        let init_dist: u8 = kani::any();
        let resp_dist: u8 = kani::any();
        let now_ms: u64 = kani::any();

        let pdu = [0x02, resp_io, oob, auth_req, key_size, init_dist, resp_dist];
        // Note: on success, on_response encodes PairingPublicKey (32+32 bytes).
        // Skip the valid-16 branch's 64-byte encode here so unwind(18) suffices,
        // and verify valid key_size=16 state transition separately.
        kani::assume(!(resp_io <= 4 && (auth_req & auth::SC != 0) && key_size == 16));
        let acts = ini.on_pdu(&pdu, now_ms);

        if resp_io > 4 {
            assert_eq!(ini.state, State::Failed);
            assert!(ini.finished());
            assert!(matches!(
                acts.as_slice(),
                [Action::Send(_), Action::Failed { reason: reason::INVALID_PARAMETERS, .. }]
            ));
        } else if auth_req & auth::SC == 0 {
            assert_eq!(ini.state, State::Failed);
            assert!(ini.finished());
            assert!(matches!(
                acts.as_slice(),
                [Action::Send(_), Action::Failed { reason: reason::AUTHENTICATION_REQUIREMENTS, .. }]
            ));
        } else {
            assert_ne!(key_size, 16);
            // Covers key_size < 7, 7..=15, and > 16 (KNOB protection).
            assert_eq!(ini.state, State::Failed);
            assert!(ini.finished());
            assert!(matches!(
                acts.as_slice(),
                [Action::Send(_), Action::Failed { reason: reason::ENCRYPTION_KEY_SIZE, .. }]
            ));
        }
        std::mem::forget(acts);
        std::mem::forget(ini);
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn prove_pairing_response_valid_sc_16byte_transitions_to_public_key() {
        let io_cap = any_iocap();
        let mut ini = init_in_state(State::WaitResponse, Method::JustWorks, io_cap);

        let resp_io: u8 = kani::any();
        kani::assume(resp_io <= 4);
        let auth_req: u8 = kani::any();
        kani::assume(auth_req & auth::SC != 0);

        let r = pdu::PairingResponse {
            io_capability: resp_io,
            oob_data_flag: 0,
            auth_req,
            maximum_encryption_key_size: 16,
            initiator_key_distribution: kani::any(),
            responder_key_distribution: kani::any(),
        };
        let acts = ini.on_response(r);
        assert_eq!(ini.state, State::WaitPublicKey);
        assert!(!ini.finished());
        assert!(matches!(acts.as_slice(), [Action::Send(bytes)] if bytes.len() == 65 && bytes[0] == 0x0C));
        std::mem::forget(acts);
        std::mem::forget(ini);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_encrypted_key_size_bounds_and_fail_closed() {
        let mut ini = init_in_state(State::WaitEncryption, Method::NumericComparison, IoCap::KeyboardDisplay);
        let resp_dist: u8 = kani::any();
        let init_dist: u8 = kani::any();
        ini.resp_dist = resp_dist;
        ini.init_dist = init_dist;

        let ok: bool = kani::any();
        let key_size: u8 = kani::any();
        let acts = ini.encrypted(ok, key_size);

        if !ok {
            assert_eq!(ini.state, State::Failed);
            assert!(matches!(
                acts.as_slice(),
                [Action::Failed { reason: reason::UNSPECIFIED_REASON, .. }]
            ));
        } else if key_size != 16 {
            // Key size outside 16 (including 7..=15 and > 16) must fail closed.
            assert_eq!(ini.state, State::Failed);
            assert!(matches!(
                acts.as_slice(),
                [Action::Send(_), Action::Failed { reason: reason::ENCRYPTION_KEY_SIZE, .. }]
            ));
        } else if resp_dist & dist::ID_KEY != 0 {
            assert_eq!(ini.state, State::WaitIdInfo);
            assert!(acts.is_empty());
        } else {
            assert_eq!(ini.state, State::Done);
            match acts.last() {
                Some(Action::Done(bond)) => {
                    assert_eq!(bond.key_size, 16);
                    assert!(bond.secure_connections);
                    assert!(bond.authenticated);
                }
                _ => panic!("expected Action::Done"),
            }
        }
        std::mem::forget(acts);
        std::mem::forget(ini);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_terminal_states_ignore_all_inputs() {
        let state = if kani::any() { State::Done } else { State::Failed };
        let mut ini = init_in_state(state, Method::NumericComparison, IoCap::KeyboardDisplay);
        assert!(ini.finished());
        assert_eq!(ini.deadline(), None);
        let pdu_fail = [0x05, kani::any()];
        let pdu_rsp = [0x02, kani::any(), 0, kani::any(), kani::any(), 0, 0];
        let now_ms: u64 = kani::any();
        let a1 = ini.on_pdu(&pdu_fail, now_ms);
        let a2 = ini.on_pdu(&pdu_rsp, now_ms);
        let a3 = ini.tick(now_ms);
        assert_eq!(ini.state, state);
        assert!(a1.is_empty() && a2.is_empty() && a3.is_empty());
        std::mem::forget((a1, a2, a3, ini));
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_id_distribution_fail_closed() {
        // WaitIdInfo -> WaitIdAddr on IdentityInformation.
        let mut ini_info = init_in_state(State::WaitIdInfo, Method::JustWorks, IoCap::NoInputNoOutput);
        let mut id_info_pdu: [u8; 17] = kani::any();
        id_info_pdu[0] = 0x08;
        let acts_info = ini_info.on_pdu(&id_info_pdu, 100);
        assert!(acts_info.is_empty());
        assert_eq!(ini_info.state, State::WaitIdAddr);
        assert_eq!(ini_info.peer_irk, Some(id_info_pdu[1..17].try_into().unwrap()));
        std::mem::forget((acts_info, ini_info));

        // WaitIdAddr rejects addr_type > 1, completes Bond on addr_type <= 1.
        let mut ini_addr = init_in_state(State::WaitIdAddr, Method::NumericComparison, IoCap::KeyboardDisplay);
        let mut id_addr_pdu: [u8; 8] = kani::any();
        id_addr_pdu[0] = 0x09;
        let acts_addr = ini_addr.on_pdu(&id_addr_pdu, 200);
        if id_addr_pdu[1] > 1 {
            assert_eq!(ini_addr.state, State::Failed);
            assert!(matches!(
                acts_addr.as_slice(),
                [Action::Send(_), Action::Failed { reason: reason::INVALID_PARAMETERS, .. }]
            ));
        } else {
            assert_eq!(ini_addr.state, State::Done);
            assert_eq!(ini_addr.peer_identity, Some((id_addr_pdu[1], id_addr_pdu[2..8].try_into().unwrap())));
        }
        std::mem::forget((acts_addr, ini_addr));
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_unexpected_pdu_in_wait_states_fails_closed() {
        let wait_states = [State::WaitPasskey, State::WaitUser, State::WaitEncryption];
        let s_idx: usize = kani::any();
        kani::assume(s_idx < wait_states.len());
        let mut ini_wait = init_in_state(wait_states[s_idx], Method::JustWorks, IoCap::NoInputNoOutput);
        let bad_pdu: [u8; 7] = [0x01, 0, 0, 0, 16, 0, 0];
        let acts_wait = ini_wait.on_pdu(&bad_pdu, 300);
        assert_eq!(ini_wait.state, State::Failed);
        assert!(matches!(
            acts_wait.as_slice(),
            [Action::Send(_), Action::Failed { reason: reason::UNSPECIFIED_REASON, .. }]
        ));
        std::mem::forget((acts_wait, ini_wait));
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_passkey_entry_fail_closed() {
        let mut pk_ini = init_in_state(State::WaitPasskey, Method::PasskeyWeEnter, IoCap::KeyboardDisplay);
        let passkey: Option<u32> = kani::any();
        kani::assume(passkey.is_none_or(|p| p > 999_999));
        let pk_acts = pk_ini.passkey_entered(passkey);
        assert_eq!(pk_ini.state, State::Failed);
        assert!(matches!(
            pk_acts.as_slice(),
            [Action::Send(_), Action::Failed { reason: reason::PASSKEY_ENTRY_FAILED, .. }]
        ));
        std::mem::forget(pk_acts);
        std::mem::forget(pk_ini);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_user_confirm_fail_closed() {
        let is_nc: bool = kani::any();
        let method = if is_nc { Method::NumericComparison } else { Method::JustWorks };
        let mut usr_ini = init_in_state(State::WaitUser, method, IoCap::KeyboardDisplay);
        let usr_acts = usr_ini.confirmed(false);
        assert_eq!(usr_ini.state, State::Failed);
        let expected_reason = if is_nc {
            reason::NUMERIC_COMPARISON_FAILED
        } else {
            reason::UNSPECIFIED_REASON
        };
        assert!(matches!(
            usr_acts.as_slice(),
            [Action::Send(_), Action::Failed { reason, .. }] if *reason == expected_reason
        ));
        std::mem::forget(usr_acts);
        std::mem::forget(usr_ini);
    }

    #[kani::proof]
    #[kani::unwind(3)]
    fn prove_timeout_tick_fail_closed() {
        let mut ini = init_in_state(State::WaitResponse, Method::JustWorks, IoCap::NoInputNoOutput);
        let tick_now: u64 = kani::any();
        let tick_acts = ini.tick(tick_now);
        if tick_now >= SMP_TIMEOUT_MS {
            assert_eq!(ini.state, State::Failed);
            assert!(matches!(tick_acts.as_slice(), [Action::Failed { .. }]));
        } else {
            assert_eq!(ini.state, State::WaitResponse);
            assert!(tick_acts.is_empty());
        }
        std::mem::forget(tick_acts);
        std::mem::forget(ini);
    }

    #[kani::proof]
    #[kani::unwind(34)]
    fn prove_drop_zeroizes_without_panic() {
        let ini = init_in_state(State::Done, Method::JustWorks, IoCap::NoInputNoOutput);
        drop(ini);
        let has_irk: bool = kani::any();
        let bond = Bond {
            ltk: kani::any(),
            key_size: 16,
            secure_connections: true,
            authenticated: true,
            method: Method::NumericComparison,
            peer_irk: has_irk.then(kani::any),
            peer_identity: None,
        };
        drop(bond);
    }
}
