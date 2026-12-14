use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use portcullis_peer::{
    allocate, app_username, lock_registry, register, register_document, register_instance,
    register_session, register_with_publisher, seat, uid_for_app, uid_for_app_instance,
    uid_for_app_publisher, uid_for_session, valid_person_persona, valid_persona, AppRegistry,
    APP_UID_BASE, PORTAL_PERSONA, VPN_PERSONA,
};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "portcullis-peer-sm-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn registry_path(&self) -> String {
        self.path.join("app-registry").to_string_lossy().into_owned()
    }

    fn seat_path(&self) -> String {
        self.path.join("active-session").to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Deterministic zero-dep xorshift64 PRNG.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() % (upper as u64)) as usize
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        &slice[self.gen_range(slice.len())]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OracleEntry {
    user: String,
    app_id: String,
    publisher: Option<[u8; 32]>,
    session: bool,
    persona: Option<String>,
    document: Option<u8>,
}

#[derive(Default)]
struct RegistryOracle {
    entries: BTreeMap<u32, OracleEntry>,
    next_uid_hint: u32,
}

impl RegistryOracle {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            next_uid_hint: APP_UID_BASE,
        }
    }

    /// Reference allocation rule: lowest uid >= APP_UID_BASE not already bound
    /// in `entries` (plus optional system account skip predicate).
    fn expected_allocate(&self, system_skip: impl Fn(u32) -> bool) -> u32 {
        let mut uid = APP_UID_BASE;
        while self.entries.contains_key(&uid) || system_skip(uid) {
            uid += 1;
        }
        uid
    }

    fn alloc_fresh_unique(&mut self) -> u32 {
        let uid = self.expected_allocate(|_| false);
        assert!(uid >= APP_UID_BASE);
        assert!(!self.entries.contains_key(&uid));
        self.next_uid_hint = self.next_uid_hint.max(uid + 1);
        uid
    }

    fn bind(&mut self, uid: u32, entry: OracleEntry) {
        self.entries.insert(uid, entry);
    }

    fn resolve(&self, uid: u32) -> Option<(&str, &str)> {
        self.entries
            .get(&uid)
            .map(|e| (e.user.as_str(), e.app_id.as_str()))
    }

    fn publisher(&self, uid: u32) -> Option<Option<[u8; 32]>> {
        self.entries.get(&uid).map(|e| e.publisher)
    }

    fn persona(&self, uid: u32) -> Option<Option<&str>> {
        self.entries.get(&uid).map(|e| e.persona.as_deref())
    }

    fn document_slot(&self, uid: u32) -> Option<u8> {
        self.entries.get(&uid)?.document
    }

    fn is_session(&self, uid: u32) -> bool {
        self.entries.get(&uid).is_some_and(|e| e.session)
    }

    fn matching_document_uids(
        &self,
        user: &str,
        app_id: &str,
        publisher: Option<&[u8; 32]>,
        persona: Option<&str>,
        document: Option<u8>,
    ) -> Vec<u32> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                !e.session
                    && e.document == document
                    && e.user == user
                    && e.app_id == app_id
                    && e.publisher.as_ref() == publisher
                    && e.persona.as_deref() == persona
            })
            .map(|(uid, _)| *uid)
            .collect()
    }

    fn matching_persona_uids(&self, user: &str, app_id: &str, persona: Option<&str>) -> Vec<u32> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                !e.session
                    && e.document.is_none()
                    && e.user == user
                    && e.app_id == app_id
                    && e.persona.as_deref() == persona
            })
            .map(|(uid, _)| *uid)
            .collect()
    }

    fn matching_session_uids(&self, user: &str, component_id: &str) -> Vec<u32> {
        self.entries
            .iter()
            .filter(|(_, e)| e.session && e.user == user && e.app_id == component_id)
            .map(|(uid, _)| *uid)
            .collect()
    }

    fn named_instances(&self, user: &str, app_id: &str) -> Vec<(u32, &str)> {
        let mut v: Vec<(u32, &str)> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                !e.session && e.document.is_none() && e.user == user && e.app_id == app_id
            })
            .filter_map(|(uid, e)| e.persona.as_deref().map(|p| (*uid, p)))
            .collect();
        v.sort_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(&b.0)));
        v
    }

    fn persona_uids(&self, user: &str, persona: &str) -> BTreeSet<(u32, String)> {
        self.entries
            .iter()
            .filter(|(_, e)| !e.session && e.user == user && e.persona.as_deref() == Some(persona))
            .map(|(uid, e)| (*uid, e.app_id.clone()))
            .collect()
    }

    fn user_uids(&self, user: &str) -> Vec<u32> {
        self.entries
            .iter()
            .filter(|(_, e)| !e.session && e.user == user)
            .map(|(uid, _)| *uid)
            .collect()
    }

    fn render_canonical(&self) -> String {
        let mut out = String::from("# canonical snapshot\n");
        for (uid, e) in &self.entries {
            out.push_str(&format!("{uid} {} {}", e.user, e.app_id));
            if e.session {
                out.push_str(" session\n");
                continue;
            }
            if let Some(p) = &e.publisher {
                out.push(' ');
                for b in p {
                    out.push_str(&format!("{b:02x}"));
                }
            }
            if let Some(persona) = &e.persona {
                out.push_str(&format!(" persona={persona}"));
            }
            if let Some(slot) = e.document {
                out.push_str(&format!(" document={slot}"));
            }
            out.push('\n');
        }
        out
    }
}

const USERS: [&str; 3] = ["alice", "bob", "carol"];
const APPS: [&str; 4] = [
    "org.atrium.mail",
    "org.atrium.sheets",
    "org.atrium.browser",
    "org.atrium.forum-bar",
];
const PERSONAS: [Option<&str>; 4] = [None, Some("work"), Some("home"), Some(PORTAL_PERSONA)];
const PUBLISHERS: [Option<[u8; 32]>; 3] = [None, Some([0x11; 32]), Some([0x22; 32])];
const DOC_SLOTS: [Option<u8>; 3] = [None, Some(0), Some(1)];

fn assert_registry_matches_oracle(
    reg: &AppRegistry,
    oracle: &RegistryOracle,
    probe_uids: &BTreeSet<u32>,
) {
    // Check uid uniqueness & exact per-uid projection.
    let mut seen_uids = BTreeSet::new();
    for uid in probe_uids {
        assert!(seen_uids.insert(*uid));
        assert_eq!(reg.resolve(*uid), oracle.resolve(*uid), "resolve({uid})");
        assert_eq!(
            reg.publisher(*uid),
            oracle.publisher(*uid),
            "publisher({uid})"
        );
        assert_eq!(reg.persona(*uid), oracle.persona(*uid), "persona({uid})");
        assert_eq!(
            reg.document_slot(*uid),
            oracle.document_slot(*uid),
            "document_slot({uid})"
        );
        assert_eq!(
            reg.is_session(*uid),
            oracle.is_session(*uid),
            "is_session({uid})"
        );
    }

    for user in USERS {
        assert_eq!(reg.user_uids(user), oracle.user_uids(user), "user_uids({user})");
        for persona in ["work", "home", PORTAL_PERSONA, VPN_PERSONA] {
            let got: BTreeSet<(u32, String)> = reg
                .persona_uids(user, persona)
                .into_iter()
                .map(|(u, a)| (u, a.to_string()))
                .collect();
            assert_eq!(
                got,
                oracle.persona_uids(user, persona),
                "persona_uids({user}, {persona})"
            );
        }

        for app in APPS {
            assert_eq!(
                reg.named_instances(user, app),
                oracle.named_instances(user, app),
                "named_instances({user}, {app})"
            );

            // Session lookups.
            let expected_sess = oracle.matching_session_uids(user, app);
            match reg.uid_for_session(user, app) {
                Some(u) => assert!(
                    expected_sess.contains(&u),
                    "uid_for_session({user}, {app}) = {u} not in {expected_sess:?}"
                ),
                None => assert!(
                    expected_sess.is_empty(),
                    "uid_for_session({user}, {app}) missing {expected_sess:?}"
                ),
            }

            // Personal / persona / publisher / document lookups.
            let expected_personal = oracle.matching_persona_uids(user, app, None);
            match reg.uid_for(user, app) {
                Some(u) => assert!(expected_personal.contains(&u)),
                None => assert!(expected_personal.is_empty()),
            }

            for persona in PERSONAS {
                let expected_p = oracle.matching_persona_uids(user, app, persona);
                match reg.uid_for_persona(user, app, persona) {
                    Some(u) => assert!(expected_p.contains(&u)),
                    None => assert!(expected_p.is_empty()),
                }

                for pub_key in &PUBLISHERS {
                    let expected_inst = oracle.matching_document_uids(
                        user,
                        app,
                        pub_key.as_ref(),
                        persona,
                        None,
                    );
                    match reg.uid_for_instance(user, app, pub_key.as_ref(), persona) {
                        Some(u) => assert!(expected_inst.contains(&u)),
                        None => assert!(expected_inst.is_empty()),
                    }
                    if persona.is_none() {
                        match reg.uid_for_publisher(user, app, pub_key.as_ref()) {
                            Some(u) => assert!(expected_inst.contains(&u)),
                            None => assert!(expected_inst.is_empty()),
                        }
                    }
                    for slot in DOC_SLOTS {
                        let expected_doc = oracle.matching_document_uids(
                            user,
                            app,
                            pub_key.as_ref(),
                            persona,
                            slot,
                        );
                        match reg.uid_for_document(user, app, pub_key.as_ref(), persona, slot) {
                            Some(u) => assert!(expected_doc.contains(&u)),
                            None => assert!(expected_doc.is_empty()),
                        }
                    }
                }
            }
        }
    }
}

fn append_corrupt_line(path: &str, variant: usize) {
    use std::io::Write;
    let payload: &[u8] = match variant % 10 {
        0 => b"50099 alice org.evil.bad not-64-hex\n",
        1 => b"50098 alice org.evil.bad 00112233\n",
        2 => b"50097 alice org.evil.bad persona=Work\n",
        3 => b"50096 alice org.evil.bad persona=personal\n",
        4 => b"50095 alice org.evil.bad session persona=work\n",
        5 => b"50094 alice org.evil.bad persona=work document=0 persona=home\n",
        6 => b"50093 alice org.evil.bad document=999\n",
        7 => b"50092 alice org.\xff.nonutf8\n",
        8 => b"50091 alice\n",
        _ => b"+50090 alice org.evil.signeduid\n",
    };
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(payload).unwrap();
}

#[derive(Default)]
struct SeatOracle {
    active: Option<String>,
    locked: Option<String>,
}

impl SeatOracle {
    fn is_locked(&self) -> bool {
        match (&self.active, &self.locked) {
            (Some(a), Some(l)) => a == l,
            _ => false,
        }
    }
}

fn run_campaign(seed: u64, steps: usize, exercise_host_allocate: bool, check_every_step: bool) {
    let dir = TempDir::new(&format!("seed-{seed}"));
    let reg_path = dir.registry_path();
    let seat_path = dir.seat_path();
    let lock_path = seat::locked_path(&seat_path);

    let mut rng = Rng::new(seed);
    let mut oracle = RegistryOracle::new();
    let mut seat_oracle = SeatOracle::default();
    let mut probe_uids: BTreeSet<u32> = [0, 1, 1000, APP_UID_BASE - 1, APP_UID_BASE].into();
    let mut allocated_uids: BTreeSet<u32> = BTreeSet::new();

    // Missing registry file loads as empty.
    let initial = AppRegistry::load(&reg_path).expect("missing file -> empty");
    assert_registry_matches_oracle(&initial, &oracle, &probe_uids);

    for step in 0..steps {
        let op = rng.gen_range(12);
        match op {
            // Allocate + register a new app/document/persona/publisher binding (if not already bound).
            0..=3 => {
                let user = *rng.pick(&USERS);
                let app = *rng.pick(&APPS);
                let publisher = *rng.pick(&PUBLISHERS);
                let persona = *rng.pick(&PERSONAS);
                let doc = *rng.pick(&DOC_SLOTS);

                let existing = oracle.matching_document_uids(
                    user,
                    app,
                    publisher.as_ref(),
                    persona,
                    doc,
                );
                if existing.is_empty() {
                    let uid = if exercise_host_allocate {
                        let _guard = lock_registry(&reg_path).unwrap();
                        let u = allocate(&reg_path).unwrap();
                        assert!(u >= APP_UID_BASE);
                        assert!(!oracle.entries.contains_key(&u));
                        assert!(allocated_uids.insert(u), "allocator reused uid {u}");
                        u
                    } else {
                        let u = oracle.alloc_fresh_unique();
                        assert!(allocated_uids.insert(u));
                        u
                    };
                    probe_uids.insert(uid);

                    if doc.is_some() {
                        register_document(
                            &reg_path,
                            uid,
                            user,
                            app,
                            publisher.as_ref(),
                            persona,
                            doc,
                        )
                        .unwrap();
                    } else if persona.is_some() {
                        register_instance(
                            &reg_path,
                            uid,
                            user,
                            app,
                            publisher.as_ref(),
                            persona,
                        )
                        .unwrap();
                    } else if publisher.is_some() {
                        register_with_publisher(&reg_path, uid, user, app, publisher.as_ref())
                            .unwrap();
                    } else {
                        register(&reg_path, uid, user, app).unwrap();
                    }
                    oracle.bind(
                        uid,
                        OracleEntry {
                            user: user.to_string(),
                            app_id: app.to_string(),
                            publisher,
                            session: false,
                            persona: persona.map(str::to_string),
                            document: doc,
                        },
                    );
                }
            }
            // Register a declared session component (distinct from app bindings).
            4 => {
                let user = *rng.pick(&USERS);
                let app = *rng.pick(&APPS);
                if oracle.matching_session_uids(user, app).is_empty() {
                    let uid = if exercise_host_allocate {
                        let _guard = lock_registry(&reg_path).unwrap();
                        let u = allocate(&reg_path).unwrap();
                        assert!(allocated_uids.insert(u));
                        u
                    } else {
                        let u = oracle.alloc_fresh_unique();
                        assert!(allocated_uids.insert(u));
                        u
                    };
                    probe_uids.insert(uid);
                    register_session(&reg_path, uid, user, app).unwrap();
                    oracle.bind(
                        uid,
                        OracleEntry {
                            user: user.to_string(),
                            app_id: app.to_string(),
                            publisher: None,
                            session: true,
                            persona: None,
                            document: None,
                        },
                    );
                }
            }
            // Update an existing uid's binding (later line replaces earlier line).
            5 => {
                if let Some(&uid) = oracle.entries.keys().nth(rng.gen_range(oracle.entries.len().max(1))) {
                    let user = *rng.pick(&USERS);
                    let app = *rng.pick(&APPS);
                    let publisher = *rng.pick(&PUBLISHERS);
                    let persona = *rng.pick(&PERSONAS);
                    let doc = *rng.pick(&DOC_SLOTS);
                    register_document(
                        &reg_path,
                        uid,
                        user,
                        app,
                        publisher.as_ref(),
                        persona,
                        doc,
                    )
                    .unwrap();
                    oracle.bind(
                        uid,
                        OracleEntry {
                            user: user.to_string(),
                            app_id: app.to_string(),
                            publisher,
                            session: false,
                            persona: persona.map(str::to_string),
                            document: doc,
                        },
                    );
                }
            }
            // Remove/compact or reset registry file and verify persistence/reload.
            6 => {
                if rng.gen_range(4) == 0 && Path::new(&reg_path).exists() {
                    // Full clear -> missing file reloads as empty.
                    fs::remove_file(&reg_path).unwrap();
                    oracle.entries.clear();
                    allocated_uids.clear();
                } else {
                    // Compact rewrite from canonical oracle snapshot -> identical reload.
                    let snap = oracle.render_canonical();
                    fs::write(&reg_path, snap.as_bytes()).unwrap();
                }
            }
            // Inject corrupt / truncated / non-UTF-8 lines -> must be voided without
            // clobbering existing valid entries or becoming unsigned/Personal.
            7 => {
                let variant = rng.gen_range(10);
                append_corrupt_line(&reg_path, variant);
                // Also try corrupting an existing bound uid with a bad line: must NOT clobber it!
                if let Some(&uid) = oracle.entries.keys().next() {
                    use std::io::Write;
                    let mut f = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&reg_path)
                        .unwrap();
                    if variant % 2 == 0 {
                        writeln!(f, "{uid} evil org.evil.x badhex").unwrap();
                    } else {
                        f.write_all(format!("{uid} evil org.").as_bytes()).unwrap();
                        f.write_all(b"\xff.x\n").unwrap();
                    }
                }
            }
            // Invalid registration attempts must fail closed without touching the file.
            8 => {
                let before = fs::read(&reg_path).unwrap_or_default();
                assert!(register_instance(
                    &reg_path,
                    APP_UID_BASE + 9000,
                    "alice",
                    "org.x.a",
                    None,
                    Some("personal")
                )
                .is_err());
                assert!(register_instance(
                    &reg_path,
                    APP_UID_BASE + 9001,
                    "alice",
                    "org.x.a",
                    None,
                    Some("BadCap")
                )
                .is_err());
                assert!(register(&reg_path, APP_UID_BASE + 9002, "alice\n50000 root evil", "org.x.a").is_err());
                assert!(register(&reg_path, APP_UID_BASE + 9003, "alice", "org.x.a # comment").is_err());
                assert!(register_session(&reg_path, APP_UID_BASE + 9004, "alice", "").is_err());
                let after = fs::read(&reg_path).unwrap_or_default();
                assert_eq!(before, after, "failed register mutated file at step {step}");
            }
            // Exercise seat state transitions.
            9 => {
                match rng.gen_range(3) {
                    0 => {
                        let u = *rng.pick(&USERS);
                        seat::set_active_at(&seat_path, u).unwrap();
                        seat_oracle.active = Some(u.to_string());
                    }
                    1 => {
                        let u = *rng.pick(&USERS);
                        seat::set_locked_at(&lock_path, Some(u)).unwrap();
                        seat_oracle.locked = Some(u.to_string());
                    }
                    _ => {
                        seat::set_locked_at(&lock_path, None).unwrap();
                        seat_oracle.locked = None;
                    }
                }
                assert_eq!(seat::active_at(&seat_path), seat_oracle.active);
                assert_eq!(seat::is_locked_at(&seat_path), seat_oracle.is_locked());
            }
            // Exercise top-level file-reading helpers and in-memory parse equivalence.
            _ => {
                if let Some(uid) = oracle
                    .entries
                    .iter()
                    .find(|(_, e)| !e.session && e.persona.is_none() && e.document.is_none())
                    .map(|(u, _)| *u)
                {
                    let e = &oracle.entries[&uid];
                    assert!(uid_for_app(&reg_path, &e.user, &e.app_id).is_some());
                    assert!(uid_for_app_publisher(
                        &reg_path,
                        &e.user,
                        &e.app_id,
                        e.publisher.as_ref()
                    )
                    .is_some());
                    assert!(uid_for_app_instance(
                        &reg_path,
                        &e.user,
                        &e.app_id,
                        e.publisher.as_ref(),
                        None
                    )
                    .is_some());
                }
                if let Some((uid, e)) = oracle.entries.iter().find(|(_, e)| e.session) {
                    assert_eq!(uid_for_session(&reg_path, &e.user, &e.app_id), Some(*uid));
                }
                let parsed = AppRegistry::parse(&oracle.render_canonical());
                assert_registry_matches_oracle(&parsed, &oracle, &probe_uids);
            }
        }

        // Reload from disk and verify every invariant against the oracle.
        if check_every_step || step + 1 == steps {
            let reg = AppRegistry::load(&reg_path).expect("reload registry");
            assert_registry_matches_oracle(&reg, &oracle, &probe_uids);
        } else {
            let reg = AppRegistry::load(&reg_path).expect("reload registry");
            for uid in &probe_uids {
                assert_eq!(reg.resolve(*uid), oracle.resolve(*uid));
                assert_eq!(reg.publisher(*uid), oracle.publisher(*uid));
                assert_eq!(reg.persona(*uid), oracle.persona(*uid));
                assert_eq!(reg.document_slot(*uid), oracle.document_slot(*uid));
                assert_eq!(reg.is_session(*uid), oracle.is_session(*uid));
            }
        }
    }

    // Verify unreadable/directory registry fails closed (never empty).
    let bad_dir = dir.path.join("not-a-file");
    fs::create_dir_all(&bad_dir).unwrap();
    let bad_s = bad_dir.to_str().unwrap();
    assert!(AppRegistry::load(bad_s).is_err());
    if exercise_host_allocate {
        assert!(allocate(bad_s).is_err());
    }
}

#[test]
fn miri_smoke_portcullis_peer_state_machine() {
    // Runs under Miri with `-Zmiri-disable-isolation` in < 10s:
    // exercises missing-file load, register*, update/replace, parse roundtrip,
    // corrupt/truncated/non-UTF-8 fail-closed refusal, uid uniqueness, and seat.
    let dir = TempDir::new("miri-smoke");
    let reg_path = dir.registry_path();
    let seat_path = dir.seat_path();
    let lock_path = seat::locked_path(&seat_path);

    let mut oracle = RegistryOracle::new();
    let mut probe_uids: BTreeSet<u32> = [0, APP_UID_BASE - 1, APP_UID_BASE].into();

    // Missing file loads empty.
    let empty = AppRegistry::load(&reg_path).unwrap();
    assert_eq!(empty.resolve(APP_UID_BASE), None);

    // Register personal, publisher, persona, document slot, and session bindings.
    let u0 = oracle.alloc_fresh_unique();
    probe_uids.insert(u0);
    register(&reg_path, u0, "alice", "org.atrium.mail").unwrap();
    oracle.bind(
        u0,
        OracleEntry {
            user: "alice".into(),
            app_id: "org.atrium.mail".into(),
            publisher: None,
            session: false,
            persona: None,
            document: None,
        },
    );

    let u1 = oracle.alloc_fresh_unique();
    probe_uids.insert(u1);
    register_instance(
        &reg_path,
        u1,
        "alice",
        "org.atrium.mail",
        Some(&[0x11; 32]),
        Some("work"),
    )
    .unwrap();
    oracle.bind(
        u1,
        OracleEntry {
            user: "alice".into(),
            app_id: "org.atrium.mail".into(),
            publisher: Some([0x11; 32]),
            session: false,
            persona: Some("work".into()),
            document: None,
        },
    );

    let u2 = oracle.alloc_fresh_unique();
    probe_uids.insert(u2);
    register_document(&reg_path, u2, "bob", "org.atrium.sheets", None, Some("home"), Some(0))
        .unwrap();
    oracle.bind(
        u2,
        OracleEntry {
            user: "bob".into(),
            app_id: "org.atrium.sheets".into(),
            publisher: None,
            session: false,
            persona: Some("home".into()),
            document: Some(0),
        },
    );

    let u3 = oracle.alloc_fresh_unique();
    probe_uids.insert(u3);
    register_session(&reg_path, u3, "alice", "org.atrium.forum-bar").unwrap();
    oracle.bind(
        u3,
        OracleEntry {
            user: "alice".into(),
            app_id: "org.atrium.forum-bar".into(),
            publisher: None,
            session: true,
            persona: None,
            document: None,
        },
    );

    // Update u0 in place by appending a new line for u0.
    register_with_publisher(&reg_path, u0, "alice", "org.atrium.mail", Some(&[0x22; 32])).unwrap();
    oracle.bind(
        u0,
        OracleEntry {
            user: "alice".into(),
            app_id: "org.atrium.mail".into(),
            publisher: Some([0x22; 32]),
            session: false,
            persona: None,
            document: None,
        },
    );

    // Inject corrupt, truncated, and non-UTF-8 lines -> must be voided and not clobber u0..=u3.
    append_corrupt_line(&reg_path, 0);
    append_corrupt_line(&reg_path, 7);
    append_corrupt_line(&reg_path, 8);
    assert!(register(&reg_path, APP_UID_BASE + 99, "alice\n50000 root x", "org.a").is_err());

    let reg = AppRegistry::load(&reg_path).unwrap();
    for uid in &probe_uids {
        assert_eq!(reg.resolve(*uid), oracle.resolve(*uid));
        assert_eq!(reg.publisher(*uid), oracle.publisher(*uid));
        assert_eq!(reg.persona(*uid), oracle.persona(*uid));
        assert_eq!(reg.document_slot(*uid), oracle.document_slot(*uid));
        assert_eq!(reg.is_session(*uid), oracle.is_session(*uid));
    }
    assert_eq!(reg.uid_for_publisher("alice", "org.atrium.mail", Some(&[0x22; 32])), Some(u0));
    assert_eq!(reg.uid_for_publisher("alice", "org.atrium.mail", None), None);
    assert_eq!(reg.uid_for_instance("alice", "org.atrium.mail", Some(&[0x11; 32]), Some("work")), Some(u1));
    assert_eq!(reg.uid_for_document("bob", "org.atrium.sheets", None, Some("home"), Some(0)), Some(u2));
    assert_eq!(reg.uid_for_session("alice", "org.atrium.forum-bar"), Some(u3));
    assert_eq!(reg.named_instances("alice", "org.atrium.mail"), vec![(u1, "work")]);

    let parsed = AppRegistry::parse(&oracle.render_canonical());
    assert_eq!(parsed.resolve(u0), oracle.resolve(u0));
    assert_eq!(parsed.user_uids("alice"), oracle.user_uids("alice"));

    seat::set_active_at(&seat_path, "alice").unwrap();
    seat::set_locked_at(&lock_path, Some("alice")).unwrap();
    assert!(seat::is_locked_at(&seat_path));
    seat::set_active_at(&seat_path, "bob").unwrap();
    assert!(!seat::is_locked_at(&seat_path));
}

#[test]
fn seeded_campaign_portcullis_peer_host_full() {
    for seed in [1u64, 2, 0xdead_beef_cafe_babe] {
        run_campaign(seed, 350, true, true);
    }
}

#[test]
fn positive_control_token_injection_and_signed_uid_refused() {
    let dir = TempDir::new("pos-ctrl");
    let reg_path = dir.registry_path();

    // Positive control 1: register* refuses newline, whitespace, `#`, control chars, empty tokens.
    assert!(register(&reg_path, 50000, "alice\n50001 root org.evil", "org.a").is_err());
    assert!(register(&reg_path, 50000, "alice # comment", "org.a").is_err());
    assert!(register(&reg_path, 50000, "alice", "org.a\tbad").is_err());
    assert!(register_session(&reg_path, 50000, "", "org.bar").is_err());
    assert!(register_session(&reg_path, 50000, "alice", "org.bar\r\n50002").is_err());
    assert!(!Path::new(&reg_path).exists());

    // Positive control 2: parse refuses signed `+` uid or `document=+0` and truncated lines.
    let reg = AppRegistry::parse(concat!(
        "+50000 alice org.a\n",
        "50001 alice org.a document=+0\n",
        "50002 alice org.a 0123456789abcdef\n",
        "50003 alice org.a\n",
    ));
    assert_eq!(reg.resolve(50000), None);
    assert_eq!(reg.resolve(50001), None);
    assert_eq!(reg.resolve(50002), None);
    assert_eq!(reg.resolve(50003), Some(("alice", "org.a")));

    // Positive control 3: persona & app_username rules.
    assert!(valid_persona(PORTAL_PERSONA));
    assert!(valid_persona(VPN_PERSONA));
    assert!(!valid_person_persona(PORTAL_PERSONA));
    assert!(!valid_person_persona(VPN_PERSONA));
    assert_eq!(app_username(50000), "atrium-app-50000");
}
