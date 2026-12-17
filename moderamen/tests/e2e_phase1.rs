//! End-to-end Phase 1 & Phase 2 Laminar-ctl integration tests (`docs/spec/game-mode.md` §§2–4, 8, 9, 11, 12.1).
//!
//! Exercises live `moderamend` (`run_server_on_listeners`) wired to all 6
//! downstream sinks (`PortcullisLeaseClient`, `MemfedClient`, `PraecodClient`,
//! `ChoragusdClient`, `FrescodClient`, `LaminarCtlClient`) plus `moderamend-status.sock`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use moderamen::downstream::{
    ChoragusReply, ChoragusRequest, ChoragusdClient, DownstreamSink, FrescodReply, FrescodRequest,
    FrescodClient, MemfedReply, MemfedRequest, MemfedClient, MultiDownstream,
    PortcullisLeaseClient, PraecoTier2Entry, PraecodClient, PraecoGameModeLeaseReq,
    PraecoGameModeReleaseReq, SocketIdentityProvider, PRAECO_OP_GAME_MODE_LEASE,
    PRAECO_OP_GAME_MODE_RELEASE,
};
use moderamen::identity::{
    apply_user_config_to_lease, resolve_focus_lease, resolve_keep_responsive_uids,
    JailInstanceInfo, SystemSnapshot,
};
use moderamen::laminar_ctl::{
    CpuBias, LamJailCpubiasReq, LamJailWeightReq, LamLaneReqFor, LamPostureLeaseReq,
    LaminarCtlBackend, LaminarCtlClient, LAMINAR_ACTIVATION_AUTO, LAMINAR_ACTIVATION_MANUAL,
    LAMINAR_POSTURE_GAME, LAMINAR_WEIGHT_TIER_S1, LAMINAR_WEIGHT_TIER_U0, LAMINAR_WEIGHT_TIER_U1,
    LAMINAR_WEIGHT_TIER_U2, LAMIOC_POSTURE_LEASE, LAMIOC_SET_JAIL_CPUBIAS,
    LAMIOC_SET_JAIL_WEIGHT, LAMIOC_UPDATE_FOR, LAM_JAIL_REQ_CLEAR, LAM_POSTURE_FLAG_RELEASE,
};
use moderamen::lease::LeaseConfig;
use moderamen::proto::{
    read_frame, write_frame, ActivationSource, FocusLease, LeaseProfile, Tier2NotificationAllow,
    WmFrame, WmLeaseRequest, WmReply, FORUM_WM_APP_ID,
};
use moderamen::auth::WmPeer;
use moderamen::server::{run_server_on_listeners, ServerConfig};
use moderamen::status::query_status_fail_open;
use moderamen::user_config::{
    config_path_for_owner, load_for_owner, load_from_path, load_from_path_fail_safe,
    parse_state_toml, AppPolicy, AppRule, NotificationRule, ENV_USER_CONFIG_BASE,
    MAX_CONFIG_BYTES, MAX_ENTRIES,
};
use portcullis_peer::AppRegistry;

static NEXT_E2E_ID: AtomicU64 = AtomicU64::new(1);
static ENV_CFG_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_E2E_ID.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/md-e2e-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    unsafe { libc::geteuid() }
}

// ── Mock `/dev/laminar-ctl` backend ──────────────────────────────────────────

#[derive(Default, Clone)]
struct MockLaminarState {
    weights: BTreeMap<String, u32>,
    biases: BTreeMap<String, u32>,
    active_posture: Option<(u32, u32)>, // (posture, activation_source)
    fd_closes: usize,
    power_policy: i32,
}

#[derive(Clone)]
struct MockLaminarBackend {
    state: Arc<Mutex<MockLaminarState>>,
}

impl MockLaminarBackend {
    fn new(power_policy: i32) -> Self {
        Self {
            state: Arc::new(Mutex::new(MockLaminarState {
                power_policy,
                ..Default::default()
            })),
        }
    }

    fn set_power_policy(&self, p: i32) {
        self.state.lock().unwrap().power_policy = p;
    }

    fn snapshot(&self) -> MockLaminarState {
        self.state.lock().unwrap().clone()
    }
}

fn decode_cstr(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

impl LaminarCtlBackend for MockLaminarBackend {
    fn set_jail_weight(&mut self, req: &LamJailWeightReq) -> io::Result<()> {
        assert_eq!(req.struct_size as usize, std::mem::size_of::<LamJailWeightReq>());
        assert_eq!(req._reserved, 0);
        let name = decode_cstr(&req.jail_name);
        let mut st = self.state.lock().unwrap();
        if req.flags & LAM_JAIL_REQ_CLEAR != 0 {
            st.weights.remove(&name);
        } else {
            assert!((16..=8192).contains(&req.weight));
            assert!((5000..=10000).contains(&req.ttl_ms));
            st.weights.insert(name, req.weight);
        }
        Ok(())
    }

    fn set_jail_cpubias(&mut self, req: &LamJailCpubiasReq) -> io::Result<()> {
        assert_eq!(req.struct_size as usize, std::mem::size_of::<LamJailCpubiasReq>());
        assert_eq!(req._reserved, 0);
        let name = decode_cstr(&req.jail_name);
        let mut st = self.state.lock().unwrap();
        if req.flags & LAM_JAIL_REQ_CLEAR != 0 {
            st.biases.remove(&name);
        } else {
            assert!((5000..=10000).contains(&req.ttl_ms));
            st.biases.insert(name, req.cpubias);
        }
        Ok(())
    }

    fn set_posture_lease(&mut self, req: &LamPostureLeaseReq) -> io::Result<()> {
        assert_eq!(req.struct_size as usize, std::mem::size_of::<LamPostureLeaseReq>());
        assert_eq!(req._reserved, 0);
        let mut st = self.state.lock().unwrap();
        if req.flags & LAM_POSTURE_FLAG_RELEASE != 0 {
            st.active_posture = None;
            return Ok(());
        }
        if st.power_policy <= 2 && req.activation_source == LAMINAR_ACTIVATION_AUTO {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        st.active_posture = Some((req.posture, req.activation_source));
        Ok(())
    }

    fn close_lease_fd(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.weights.clear();
        st.biases.clear();
        st.active_posture = None;
        st.fd_closes += 1;
    }

    fn read_power_policy(&self) -> Option<i32> {
        Some(self.state.lock().unwrap().power_policy)
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn laminar_abi_ioctl_numbers_and_struct_layouts_match_c_header() {
    assert_eq!(std::mem::size_of::<LamLaneReqFor>(), 32);
    assert_eq!(std::mem::size_of::<LamJailWeightReq>(), 160);
    assert_eq!(std::mem::size_of::<LamJailCpubiasReq>(), 160);
    assert_eq!(std::mem::size_of::<LamPostureLeaseReq>(), 24);

    assert_eq!(LAMIOC_UPDATE_FOR, 0x8020_4c09);
    assert_eq!(LAMIOC_SET_JAIL_WEIGHT, 0x80a0_4c0a);
    assert_eq!(LAMIOC_SET_JAIL_CPUBIAS, 0x80a0_4c0b);
    assert_eq!(LAMIOC_POSTURE_LEASE, 0x8018_4c0c);
}

#[test]
fn laminar_ctl_client_enforces_tiers_battery_saver_and_cdevpriv_revert() {
    let backend = MockLaminarBackend::new(5); // Balanced posture (> 2)
    let mut client = LaminarCtlClient::new(backend.clone());

    let mut lease = FocusLease {
        lease_id: 77,
        owner: "alice".into(),
        persona: None,
        focused_uid: 50_010,
        game_jail: ("app-org-atrium-game".into(), 101),
        worker_jails: vec![("worker-game-physics".into(), 102)],
        worker_uids: vec![],
        companion_uids: vec![50_011],
        companion_jails: vec![("app-org-atrium-voice".into(), 103)],
        background_jails: vec![
            ("app-org-atrium-navigator".into(), 104),
            ("atrium-jaild".into(), 1), // S1 defense-in-depth check
        ],
        tier2_allow: vec![],
        background_io_shaping: true,
        background_net_shaping: true,
        surface_id: 1,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
        ttl_ms: 8_000,
    };

    client.apply(&lease);
    let st = backend.snapshot();
    assert_eq!(
        st.weights.get("app-org-atrium-game"),
        Some(&LAMINAR_WEIGHT_TIER_U0)
    );
    assert_eq!(
        st.weights.get("worker-game-physics"),
        Some(&LAMINAR_WEIGHT_TIER_U0)
    );
    assert_eq!(
        st.weights.get("app-org-atrium-voice"),
        Some(&LAMINAR_WEIGHT_TIER_U1)
    );
    assert_eq!(
        st.weights.get("app-org-atrium-navigator"),
        Some(&LAMINAR_WEIGHT_TIER_U2)
    );
    assert_eq!(
        st.biases.get("app-org-atrium-game"),
        Some(&(CpuBias::PreferPerformance as u32))
    );
    assert_eq!(
        st.biases.get("app-org-atrium-navigator"),
        Some(&(CpuBias::PreferHousekeeping as u32))
    );
    assert!(
        !st.weights.contains_key("atrium-jaild"),
        "Tier S1 jail must never be lowered to U2"
    );
    assert_eq!(
        st.active_posture,
        Some((LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_AUTO))
    );
    assert!(LAMINAR_WEIGHT_TIER_S1 > LAMINAR_WEIGHT_TIER_U0);

    // Battery Saver enabled mid-lease (`power_policy = 2`): Auto posture lease MUST drop!
    backend.set_power_policy(2);
    client.refresh(&lease);
    assert_eq!(backend.snapshot().active_posture, None);

    // Manual override (`Super+G`) IS permitted even under Battery Saver (`power_policy = 0`).
    backend.set_power_policy(0);
    lease.activated_by = ActivationSource::Manual;
    client.refresh(&lease);
    assert_eq!(
        backend.snapshot().active_posture,
        Some((LAMINAR_POSTURE_GAME, LAMINAR_ACTIVATION_MANUAL))
    );

    // Removing a background jail clears its overrides on refresh.
    lease.background_jails.clear();
    client.refresh(&lease);
    assert!(!backend.snapshot().weights.contains_key("app-org-atrium-navigator"));

    // Revoke clears everything and closes `/dev/laminar-ctl` fd (`cdevpriv` dtor).
    client.revoke(&lease);
    let final_st = backend.snapshot();
    assert!(final_st.weights.is_empty());
    assert!(final_st.biases.is_empty());
    assert_eq!(final_st.active_posture, None);
    assert_eq!(final_st.fd_closes, 1);
}

#[derive(Default)]
struct SimulatedDownstreamState {
    permanent_rctl_writebps: BTreeMap<String, u64>,
    effective_rctl_writebps: BTreeMap<String, u64>,
    dummynet_tiers: BTreeMap<String, String>,
    memfed_overrides: BTreeMap<String, f64>,
    praeco_leases: BTreeSet<String>,
    praeco_tier2_allows: BTreeMap<String, Vec<PraecoTier2Entry>>,
    praeco_flushed_summaries: usize,
    choragus_active_leases: BTreeSet<u64>,
    frescod_keep_screen_on: BTreeSet<u64>,
    frescod_gpu_priority: BTreeMap<u64, (u32, Vec<u32>, Vec<u32>)>,
    frescod_vram_evictions: usize,
}

#[test]
fn e2e_live_moderamend_all_subsystems_eof_and_heartbeat_hang_recovery() {
    let _env_guard = ENV_CFG_LOCK.lock().unwrap();
    let dir = TempDir::new("full");
    let wm_sock = dir.path.join("wm.sock");
    let status_sock = dir.path.join("status.sock");
    let port_sock = dir.path.join("port.sock");
    let memfed_sock = dir.path.join("memfed.sock");
    let choragus_sock = dir.path.join("choragus.sock");
    let frescod_sock = dir.path.join("frescod.sock");
    let praeco_sock = dir.path.join("praeco.sock");
    let registry_path = dir.path.join("app-registry");
    let seat_path = dir.path.join("active-session");

    let my_uid = current_uid();
    fs::write(
        &registry_path,
        format!(
            "{my_uid} alice org.atrium.forum-wm session\n\
             50010 alice org.atrium.game\n\
             50011 alice org.atrium.voice\n\
             50012 alice org.atrium.navigator\n"
        ),
    )
    .unwrap();
    fs::write(&seat_path, "alice\n").unwrap();

    let state = Arc::new(Mutex::new(SimulatedDownstreamState::default()));
    {
        let mut st = state.lock().unwrap();
        st.permanent_rctl_writebps
            .insert("app-org-atrium-navigator".into(), 50_000_000);
        st.permanent_rctl_writebps
            .insert("system-fabrica-1".into(), 5_000_000);
        st.effective_rctl_writebps = st.permanent_rctl_writebps.clone();
    }

    let stop = Arc::new(AtomicBool::new(false));

    // 1. Mock portcullisd + jaild (snapshot + rctl + dummynet + EOF cleanup)
    let port_l = UnixListener::bind(&port_sock).unwrap();
    port_l.set_nonblocking(true).unwrap();
    let port_st = state.clone();
    let port_stop = stop.clone();
    let port_t = std::thread::spawn(move || {
        let mut handles = Vec::new();
        while !port_stop.load(Ordering::Relaxed) {
            match port_l.accept() {
                Ok((mut s, _)) => {
                    let st = port_st.clone();
                    let h = std::thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut r = BufReader::new(s.try_clone().unwrap());
                        let mut line = String::new();
                        let mut conn_rctl = Vec::new();
                        let mut conn_qos = Vec::new();
                        loop {
                            line.clear();
                            match r.read_line(&mut line) {
                                Ok(0) => break, // EOF -> fail-closed cleanup!
                                Ok(_) => {
                                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                                    match v["op"].as_str().unwrap() {
                                        "hello" => {
                                            let _ = writeln!(s, r#"{{"kind":"hello","version":1}}"#);
                                        }
                                        "instance_snapshot" => {
                                            let _ = writeln!(
                                                s,
                                                r#"{{"kind":"instance_snapshot","instances":[{{"uid":50010,"owner":"alice","app_id":"org.atrium.game","persona":null,"jail_name":"app-org-atrium-game","jail_gen":101,"worker_jails":[{{"jail_name":"worker-phys","jail_gen":102}}]}},{{"uid":50011,"owner":"alice","app_id":"org.atrium.voice","persona":null,"jail_name":"app-org-atrium-voice","jail_gen":103,"worker_jails":[]}},{{"uid":50012,"owner":"alice","app_id":"org.atrium.navigator","persona":null,"jail_name":"app-org-atrium-navigator","jail_gen":104,"worker_jails":[]}}],"build_jails":[{{"jail_name":"system-fabrica-1","jail_gen":501}}]}}"#
                                            );
                                        }
                                        "govern_game_mode_rctl" => {
                                            let j = v["jail_name"].as_str().unwrap().to_string();
                                            let cap = v["writebps"].as_u64().unwrap_or(u64::MAX);
                                            let mut g = st.lock().unwrap();
                                            let base = *g.permanent_rctl_writebps.get(&j).unwrap_or(&u64::MAX);
                                            g.effective_rctl_writebps.insert(j.clone(), base.min(cap));
                                            conn_rctl.push(j);
                                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                                        }
                                        "govern_clear_game_mode_rctl" => {
                                            let j = v["jail_name"].as_str().unwrap().to_string();
                                            let mut g = st.lock().unwrap();
                                            if let Some(base) = g.permanent_rctl_writebps.get(&j).copied() {
                                                g.effective_rctl_writebps.insert(j, base);
                                            }
                                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                                        }
                                        "govern_game_mode_net_qos" => {
                                            let j = v["jail_name"].as_str().unwrap().to_string();
                                            let tier = v["tier"].as_str().unwrap().to_string();
                                            st.lock().unwrap().dummynet_tiers.insert(j.clone(), tier);
                                            conn_qos.push(j);
                                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                                        }
                                        "govern_clear_game_mode_net_qos" => {
                                            let j = v["jail_name"].as_str().unwrap().to_string();
                                            st.lock().unwrap().dummynet_tiers.remove(&j);
                                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                                        }
                                        _ => {
                                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                                        }
                                    }
                                }
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
                                Err(_) => break,
                            }
                        }
                        // Connection EOF restores permanent manifest ceilings and flushes dummynet!
                        let mut g = st.lock().unwrap();
                        for j in conn_rctl {
                            if let Some(base) = g.permanent_rctl_writebps.get(&j).copied() {
                                g.effective_rctl_writebps.insert(j, base);
                            }
                        }
                        for j in conn_qos {
                            g.dummynet_tiers.remove(&j);
                        }
                    });
                    handles.push(h);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        for h in handles {
            let _ = h.join();
        }
    });

    // 2. Mock memfed
    let mem_l = UnixListener::bind(&memfed_sock).unwrap();
    mem_l.set_nonblocking(true).unwrap();
    let mem_st = state.clone();
    let mem_stop = stop.clone();
    let mem_t = std::thread::spawn(move || {
        while !mem_stop.load(Ordering::Relaxed) {
            match mem_l.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    while !mem_stop.load(Ordering::Relaxed) {
                        match read_frame::<MemfedRequest, _>(&mut s) {
                            Ok(Some(MemfedRequest::SetTierWeights { lease_id, overrides, .. })) => {
                                let mut g = mem_st.lock().unwrap();
                                for o in &overrides {
                                    g.memfed_overrides.insert(o.jail_name.clone(), o.weight);
                                }
                                let _ = write_frame(&mut s, &MemfedReply::Ok { lease_id, expires_in_ms: 8000, active_overrides: overrides.len() });
                            }
                            Ok(Some(MemfedRequest::ClearTierWeights { lease_id })) => {
                                mem_st.lock().unwrap().memfed_overrides.clear();
                                let _ = write_frame(&mut s, &MemfedReply::Cleared { lease_id });
                            }
                            Ok(Some(MemfedRequest::Ping)) => {
                                let _ = write_frame(&mut s, &MemfedReply::Pong);
                            }
                            Ok(None) => {
                                mem_st.lock().unwrap().memfed_overrides.clear();
                                break;
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
                            Err(_) => {
                                mem_st.lock().unwrap().memfed_overrides.clear();
                                break;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    // 3. Mock choragusd
    let cho_l = UnixListener::bind(&choragus_sock).unwrap();
    cho_l.set_nonblocking(true).unwrap();
    let cho_st = state.clone();
    let cho_stop = stop.clone();
    let cho_t = std::thread::spawn(move || {
        while !cho_stop.load(Ordering::Relaxed) {
            match cho_l.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    while !cho_stop.load(Ordering::Relaxed) {
                        match read_frame::<ChoragusRequest, _>(&mut s) {
                            Ok(Some(ChoragusRequest::QueryCompanions { owner, .. })) => {
                                let _ = write_frame(&mut s, &ChoragusReply::Companions { owner, companion_uids: vec![50_011] });
                            }
                            Ok(Some(ChoragusRequest::AcquireLease { lease_id, .. }))
                            | Ok(Some(ChoragusRequest::RefreshLease { lease_id, .. })) => {
                                cho_st.lock().unwrap().choragus_active_leases.insert(lease_id);
                                let _ = write_frame(&mut s, &ChoragusReply::LeaseOk { lease_id, expires_in_ms: 8000, affected_streams: 1, target_fill_frames: 256 });
                            }
                            Ok(Some(ChoragusRequest::ReleaseLease { lease_id, .. })) => {
                                cho_st.lock().unwrap().choragus_active_leases.remove(&lease_id);
                                let _ = write_frame(&mut s, &ChoragusReply::Released { lease_id });
                            }
                            Ok(None) => {
                                cho_st.lock().unwrap().choragus_active_leases.clear();
                                break;
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
                            Err(_) => {
                                cho_st.lock().unwrap().choragus_active_leases.clear();
                                break;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    // 4. Mock frescod
    let fre_l = UnixListener::bind(&frescod_sock).unwrap();
    fre_l.set_nonblocking(true).unwrap();
    let fre_st = state.clone();
    let fre_stop = stop.clone();
    let fre_t = std::thread::spawn(move || {
        while !fre_stop.load(Ordering::Relaxed) {
            match fre_l.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    while !fre_stop.load(Ordering::Relaxed) {
                        match read_frame::<FrescodRequest, _>(&mut s) {
                            Ok(Some(FrescodRequest::KeepScreenOn { lease_id, .. })) => {
                                fre_st.lock().unwrap().frescod_keep_screen_on.insert(lease_id);
                                let _ = write_frame(&mut s, &FrescodReply::LeaseOk { lease_id, expires_in_ms: 8000 });
                            }
                            Ok(Some(FrescodRequest::ReleaseKeepScreenOn { lease_id })) => {
                                fre_st.lock().unwrap().frescod_keep_screen_on.remove(&lease_id);
                                let _ = write_frame(&mut s, &FrescodReply::Released { lease_id });
                            }
                            Ok(Some(FrescodRequest::SetGpuPriority { lease_id, u0_uid, u1_uids, worker_uids, .. })) => {
                                fre_st.lock().unwrap().frescod_gpu_priority.insert(lease_id, (u0_uid, u1_uids, worker_uids));
                                let _ = write_frame(&mut s, &FrescodReply::GpuPriorityOk { lease_id, expires_in_ms: 8000, updated_queues: 1 });
                            }
                            Ok(Some(FrescodRequest::ClearGpuPriority { lease_id })) => {
                                fre_st.lock().unwrap().frescod_gpu_priority.remove(&lease_id);
                                let _ = write_frame(&mut s, &FrescodReply::Released { lease_id });
                            }
                            Ok(Some(FrescodRequest::EvictBackgroundVram { .. })) => {
                                fre_st.lock().unwrap().frescod_vram_evictions += 1;
                                let _ = write_frame(&mut s, &FrescodReply::VramEvicted { freed_bytes: 0, evicted_bos: 0, suspended_queues: 0 });
                            }
                            Ok(Some(FrescodRequest::QueryActivity | FrescodRequest::SetDisplayBlank { .. } | FrescodRequest::QueryIdleMs)) => {}
                            Ok(None) => {
                                let mut g = fre_st.lock().unwrap();
                                g.frescod_keep_screen_on.clear();
                                g.frescod_gpu_priority.clear();
                                break;
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
                            Err(_) => {
                                let mut g = fre_st.lock().unwrap();
                                g.frescod_keep_screen_on.clear();
                                g.frescod_gpu_priority.clear();
                                break;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    // 5. Mock praecod
    let pra_l = UnixListener::bind(&praeco_sock).unwrap();
    pra_l.set_nonblocking(true).unwrap();
    let pra_st = state.clone();
    let pra_stop = stop.clone();
    let pra_t = std::thread::spawn(move || {
        while !pra_stop.load(Ordering::Relaxed) {
            match pra_l.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut c = aqueduct::Connection::wrap(s).unwrap();
                    while !pra_stop.load(Ordering::Relaxed) {
                        match c.recv_message() {
                            Ok(msg) if msg.op == PRAECO_OP_GAME_MODE_LEASE => {
                                let req: PraecoGameModeLeaseReq = postcard::from_bytes(&msg.payload).unwrap();
                                let mut g = pra_st.lock().unwrap();
                                g.praeco_leases.insert(req.owner.clone());
                                g.praeco_tier2_allows.insert(req.owner, req.tier2_allow);
                                let mut rep = vec![0u8];
                                rep.extend_from_slice(&req.lease_id.to_le_bytes());
                                let _ = c.send_message(aqueduct::classes::CLASS_NOTIFY, PRAECO_OP_GAME_MODE_LEASE, aqueduct::envelope::flag::IS_RESPONSE, &rep);
                            }
                            Ok(msg) if msg.op == PRAECO_OP_GAME_MODE_RELEASE => {
                                let req: PraecoGameModeReleaseReq = postcard::from_bytes(&msg.payload).unwrap();
                                let mut g = pra_st.lock().unwrap();
                                if g.praeco_leases.remove(&req.owner) {
                                    g.praeco_flushed_summaries += 1;
                                }
                                let mut rep = vec![0u8];
                                rep.extend_from_slice(&req.lease_id.to_le_bytes());
                                let _ = c.send_message(aqueduct::classes::CLASS_NOTIFY, PRAECO_OP_GAME_MODE_RELEASE, aqueduct::envelope::flag::IS_RESPONSE, &rep);
                            }
                            Ok(_) => {}
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
                            Err(_) => {
                                let mut g = pra_st.lock().unwrap();
                                if !g.praeco_leases.is_empty() {
                                    g.praeco_leases.clear();
                                    g.praeco_flushed_summaries += 1;
                                }
                                break;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    // 6. Start live moderamend server wired to ALL 6 sinks (short 600 ms heartbeat timeout to test SIGSTOP hang recovery)
    let wm_listener = UnixListener::bind(&wm_sock).unwrap();
    let status_listener = UnixListener::bind(&status_sock).unwrap();
    let cfg = ServerConfig {
        wm_socket: wm_sock.clone(),
        status_socket: status_sock.clone(),
        registry_path: registry_path.clone(),
        seat_path: seat_path.clone(),
        lease: LeaseConfig {
            heartbeat_timeout: Duration::from_millis(600),
            focus_debounce: Duration::from_millis(400),
            downstream_ttl: Duration::from_millis(6000),
            downstream_refresh: Duration::from_millis(250),
            throttle_other_users: false,
        },
    };
    let laminar_backend = MockLaminarBackend::new(5);
    let laminar_probe = laminar_backend.clone();
    let srv_stop = stop.clone();
    let port_sock_c = port_sock.clone();
    let choragus_sock_c = choragus_sock.clone();
    let srv = std::thread::spawn(move || {
        let id = SocketIdentityProvider {
            portcullis_sock: Some(port_sock_c.clone()),
            choragus_sock: choragus_sock_c.clone(),
        };
        let mut downstream = MultiDownstream::new();
        downstream.push(Box::new(PortcullisLeaseClient::new(port_sock_c)));
        downstream.push(Box::new(MemfedClient::new(memfed_sock)));
        downstream.push(Box::new(PraecodClient::new(praeco_sock)));
        downstream.push(Box::new(ChoragusdClient::new(choragus_sock_c)));
        downstream.push(Box::new(FrescodClient::new(frescod_sock)));
        downstream.push(Box::new(LaminarCtlClient::new(laminar_backend)));
        run_server_on_listeners(cfg, wm_listener, status_listener, &id, &mut downstream, srv_stop).unwrap();
    });

    // Acquire lease via forum-wm
    let mut wm = UnixStream::connect(&wm_sock).unwrap();
    wm.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let req = WmLeaseRequest {
        lease_id: 901,
        focused_uid: 50_010,
        surface_id: 3,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
    };
    write_frame(&mut wm, &WmFrame::Acquire(req)).unwrap();
    let reply: WmReply = read_frame(&mut wm).unwrap().unwrap();
    assert!(matches!(reply, WmReply::Granted { lease_id: 901, .. }));

    // Status socket reports active (fail-open helper reads live snapshot)
    let st_snap = query_status_fail_open(&status_sock, Duration::from_secs(1));
    assert!(st_snap.active);
    assert_eq!(st_snap.owner.as_deref(), Some("alice"));
    assert_eq!(st_snap.game_jail, Some(("app-org-atrium-game".into(), 101)));

    // Verify all 6 downstream subsystems applied the lease cleanly!
    {
        let st = state.lock().unwrap();
        // Navigator ceiling 50M capped to 10M; fabrica ceiling 5M stays 5M (never weakened!)
        assert_eq!(st.effective_rctl_writebps.get("app-org-atrium-navigator"), Some(&10_485_760));
        assert_eq!(st.effective_rctl_writebps.get("system-fabrica-1"), Some(&5_000_000));
        assert_eq!(st.dummynet_tiers.get("app-org-atrium-game").map(String::as_str), Some("priority"));
        assert_eq!(st.dummynet_tiers.get("app-org-atrium-navigator").map(String::as_str), Some("bulk_cap"));
        assert_eq!(st.memfed_overrides.get("app-org-atrium-game"), Some(&10.0));
        assert!(st.praeco_leases.contains("alice"));
        assert!(st.choragus_active_leases.contains(&901));
        assert!(st.frescod_keep_screen_on.contains(&901));
        assert_eq!(st.frescod_gpu_priority.get(&901), Some(&(50_010, vec![50_011], vec![])));
        assert_eq!(st.frescod_vram_evictions, 1);
    }
    assert_eq!(laminar_probe.snapshot().weights.get("app-org-atrium-game"), Some(&LAMINAR_WEIGHT_TIER_U0));

    // Simulate `forum-wm` live-hang (`SIGSTOP`: keep socket open, stop sending heartbeats)
    std::thread::sleep(Duration::from_millis(850));
    let expired_snap = query_status_fail_open(&status_sock, Duration::from_secs(1));
    assert!(!expired_snap.active, "missed heartbeat must fail-closed revoke");

    // Verify EVERY subsystem reverted and manifest ceilings were restored!
    {
        let st = state.lock().unwrap();
        assert_eq!(st.effective_rctl_writebps.get("app-org-atrium-navigator"), Some(&50_000_000));
        assert_eq!(st.effective_rctl_writebps.get("system-fabrica-1"), Some(&5_000_000));
        assert!(st.dummynet_tiers.is_empty());
        assert!(st.memfed_overrides.is_empty());
        assert!(st.praeco_leases.is_empty());
        assert!(st.praeco_flushed_summaries >= 1);
        assert!(st.choragus_active_leases.is_empty());
        assert!(st.frescod_keep_screen_on.is_empty());
        assert!(st.frescod_gpu_priority.is_empty());
    }
    assert!(laminar_probe.snapshot().weights.is_empty());
    assert!(laminar_probe.snapshot().fd_closes >= 1);

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();
    port_t.join().unwrap();
    mem_t.join().unwrap();
    cho_t.join().unwrap();
    fre_t.join().unwrap();
    pra_t.join().unwrap();
}

struct EnvBaseGuard {
    prev: Option<std::ffi::OsString>,
}

impl EnvBaseGuard {
    fn set(val: &std::path::Path) -> Self {
        let prev = std::env::var_os(ENV_USER_CONFIG_BASE);
        // SAFETY: callers hold `ENV_CFG_LOCK` for the full scope.
        unsafe { std::env::set_var(ENV_USER_CONFIG_BASE, val) };
        Self { prev }
    }
}

impl Drop for EnvBaseGuard {
    fn drop(&mut self) {
        // SAFETY: callers hold `ENV_CFG_LOCK` for the full scope.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(ENV_USER_CONFIG_BASE, v),
                None => std::env::remove_var(ENV_USER_CONFIG_BASE),
            }
        }
    }
}

#[test]
fn user_config_parser_and_adversarial_file_guards() {
    let dir = TempDir::new("ucfg");

    // 1. Owner traversal/invalid token validation refuses to construct path.
    assert!(config_path_for_owner("").is_none());
    assert!(config_path_for_owner("../bob").is_none());
    assert!(config_path_for_owner("alice/sub").is_none());
    assert!(config_path_for_owner("alice\0bob").is_none());
    assert!(config_path_for_owner("alice_1-ok").is_some());

    // 2. Valid Curia-rendered TOML parses accurately.
    let valid_toml = r#"
[game_mode]
background_io_shaping = false
background_net_shaping = true

[[notifications]]
app_id = "org.atrium.calls"
allowed = true
chime_only = false

[[notifications]]
app_id = "org.atrium.alarms"
allowed = true
chime_only = false

[[notifications]]
app_id = "org.atrium.chat"
allowed = true
chime_only = true

[[notifications]]
app_id = "org.atrium.spam"
allowed = false
chime_only = false

[[apps]]
app_id = "org.atrium.voice"
keep_responsive = true

[[apps]]
app_id = "org.atrium.browser"
keep_responsive = false
"#;
    let valid_path = dir.path.join("valid.toml");
    fs::write(&valid_path, valid_toml).unwrap();
    let parsed = load_from_path(&valid_path).unwrap().unwrap();
    assert!(!parsed.background_io_shaping);
    assert!(parsed.background_net_shaping);
    assert_eq!(
        parsed.notifications,
        vec![
            NotificationRule {
                app_id: "org.atrium.calls".into(),
                label: String::new(),
                system_default: false,
                allowed: true,
                chime_only: false,
            },
            NotificationRule {
                app_id: "org.atrium.alarms".into(),
                label: String::new(),
                system_default: false,
                allowed: true,
                chime_only: false,
            },
            NotificationRule {
                app_id: "org.atrium.chat".into(),
                label: String::new(),
                system_default: false,
                allowed: true,
                chime_only: true,
            },
            NotificationRule {
                app_id: "org.atrium.spam".into(),
                label: String::new(),
                system_default: false,
                allowed: false,
                chime_only: false,
            },
        ]
    );
    assert_eq!(
        parsed.apps,
        vec![
            AppRule {
                app_id: "org.atrium.voice".into(),
                display_name: String::new(),
                policy: AppPolicy::Auto,
                declared_game_hint: false,
                hint_consented: false,
                keep_responsive: true,
            },
            AppRule {
                app_id: "org.atrium.browser".into(),
                display_name: String::new(),
                policy: AppPolicy::Auto,
                declared_game_hint: false,
                hint_consented: false,
                keep_responsive: false,
            },
        ]
    );

    // 3. Symlink rejected cleanly (`O_NOFOLLOW` + `symlink_metadata`), fail-safe returns defaults.
    let link_path = dir.path.join("link.toml");
    std::os::unix::fs::symlink(&valid_path, &link_path).unwrap();
    assert!(load_from_path(&link_path).is_err());
    let link_fallback = load_from_path_fail_safe(&link_path);
    assert!(link_fallback.background_io_shaping);
    assert!(link_fallback.background_net_shaping);

    // 4. Directory (non-regular file) rejected.
    let subdir = dir.path.join("subdir.toml");
    fs::create_dir(&subdir).unwrap();
    assert!(load_from_path(&subdir).is_err());

    // 5. Oversized config (> MAX_CONFIG_BYTES) rejected before buffering full payload.
    let big_path = dir.path.join("big.toml");
    let big_data = format!("[game_mode]\n# {}\n", "a".repeat(MAX_CONFIG_BYTES + 128));
    fs::write(&big_path, big_data).unwrap();
    assert!(load_from_path(&big_path).is_err());

    // 6. Entry count bound (> MAX_ENTRIES) bounded cleanly to MAX_ENTRIES.
    let mut many = String::from("[game_mode]\n");
    for i in 0..=MAX_ENTRIES {
        many.push_str(&format!(
            "[[apps]]\napp_id = \"org.example.app{i}\"\nkeep_responsive = true\n"
        ));
    }
    assert_eq!(parse_state_toml(&many).unwrap().apps.len(), MAX_ENTRIES);

    // 7. Malformed TOML fails safe to defaults (Calls/Alarms allowed, shaping enabled).
    let bad_path = dir.path.join("bad.toml");
    fs::write(&bad_path, "[unknown_section]\nnot = [valid\n").unwrap();
    assert!(load_from_path(&bad_path).is_err());
    let bad_fallback = load_from_path_fail_safe(&bad_path);
    assert!(bad_fallback.background_io_shaping);
    assert!(bad_fallback.background_net_shaping);
    assert_eq!(bad_fallback.notifications.len(), 2);

    // 8. `resolve_keep_responsive_uids` + `apply_user_config_to_lease` wire rules onto lease.
    let reg = AppRegistry::parse(concat!(
        "50010 alice org.atrium.game\n",
        "50011 alice org.atrium.voice\n",
        "50012 alice org.atrium.navigator\n",
        "50020 bob org.atrium.voice\n",
    ));
    let snap = SystemSnapshot {
        instances: vec![
            JailInstanceInfo {
                uid: 50_010,
                owner: "alice".into(),
                app_id: "org.atrium.game".into(),
                persona: None,
                jail_name: "app-org-atrium-game".into(),
                jail_gen: 1,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: true,
            },
            JailInstanceInfo {
                uid: 50_011,
                owner: "alice".into(),
                app_id: "org.atrium.voice".into(),
                persona: None,
                jail_name: "app-org-atrium-voice".into(),
                jail_gen: 2,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
            JailInstanceInfo {
                uid: 50_020,
                owner: "bob".into(),
                app_id: "org.atrium.voice".into(),
                persona: None,
                jail_name: "app-org-atrium-voice-bob".into(),
                jail_gen: 3,
                worker_jails: vec![],
                tier_s1: false,
                batch_worker: false,
                interactive_realtime: false,
            },
        ],
    };
    let mut keep_uids = resolve_keep_responsive_uids(
        "alice",
        &parsed.keep_responsive_app_ids(),
        &snap,
        &reg,
        50_010,
    );
    assert_eq!(keep_uids, vec![50_011]); // ignores Bob's matching app_id & excluded game uid
    keep_uids.push(50_011);

    let peer = WmPeer {
        uid: 50_001,
        owner: "alice".into(),
        app_id: FORUM_WM_APP_ID.into(),
    };
    let req = WmLeaseRequest {
        lease_id: 88,
        focused_uid: 50_010,
        surface_id: 1,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
    };
    let mut lease = resolve_focus_lease(&peer, &req, &snap, &keep_uids, &[], &reg, false).unwrap();
    apply_user_config_to_lease(&mut lease, &parsed);
    assert!(!lease.background_io_shaping);
    assert!(lease.background_net_shaping);
    assert_eq!(
        lease.tier2_allow,
        vec![
            Tier2NotificationAllow {
                app_id: "org.atrium.calls".into(),
                chime_only: false,
            },
            Tier2NotificationAllow {
                app_id: "org.atrium.alarms".into(),
                chime_only: false,
            },
            Tier2NotificationAllow {
                app_id: "org.atrium.chat".into(),
                chime_only: true,
            },
        ]
    );
}

#[test]
fn e2e_wave3_curia_config_praeco_tier2_frescod_gpu_and_shaping_toggles() {
    let _env_guard = ENV_CFG_LOCK.lock().unwrap();
    let dir = TempDir::new("w3e2e");
    let cfg_base = dir.path.join("curia");
    let alice_cfg_dir = cfg_base.join("alice");
    fs::create_dir_all(&alice_cfg_dir).unwrap();
    fs::write(
        alice_cfg_dir.join("game-mode.toml"),
        r#"
[game_mode]
background_io_shaping = false
background_net_shaping = false

[[notifications]]
app_id = "org.atrium.calls"
allowed = true
chime_only = false

[[notifications]]
app_id = "org.atrium.alarms"
allowed = true
chime_only = false

[[notifications]]
app_id = "org.atrium.chat"
allowed = true
chime_only = true

[[notifications]]
app_id = "org.atrium.noise"
allowed = false
chime_only = false

[[apps]]
app_id = "org.atrium.navigator"
keep_responsive = true
"#,
    )
    .unwrap();
    let _env_base = EnvBaseGuard::set(&cfg_base);
    assert_eq!(
        load_for_owner("alice").keep_responsive_app_ids(),
        vec!["org.atrium.navigator".to_string()]
    );

    let wm_sock = dir.path.join("wm.sock");
    let status_sock = dir.path.join("status.sock");
    let port_sock = dir.path.join("port.sock");
    let memfed_sock = dir.path.join("memfed.sock");
    let choragus_sock = dir.path.join("choragus.sock");
    let frescod_sock = dir.path.join("frescod.sock");
    let praeco_sock = dir.path.join("praeco.sock");
    let registry_path = dir.path.join("app-registry");
    let seat_path = dir.path.join("active-session");

    let my_uid = current_uid();
    fs::write(
        &registry_path,
        format!(
            "{my_uid} alice org.atrium.forum-wm session\n\
             50010 alice org.atrium.game\n\
             50011 alice org.atrium.voice\n\
             50012 alice org.atrium.navigator\n"
        ),
    )
    .unwrap();
    fs::write(&seat_path, "alice\n").unwrap();

    let state = Arc::new(Mutex::new(SimulatedDownstreamState::default()));
    {
        let mut st = state.lock().unwrap();
        st.permanent_rctl_writebps
            .insert("app-org-atrium-navigator".into(), 50_000_000);
        st.effective_rctl_writebps = st.permanent_rctl_writebps.clone();
    }
    let stop = Arc::new(AtomicBool::new(false));

    // Mock portcullisd
    let port_l = UnixListener::bind(&port_sock).unwrap();
    port_l.set_nonblocking(true).unwrap();
    let port_st = state.clone();
    let port_stop = stop.clone();
    let port_t = std::thread::spawn(move || {
        while !port_stop.load(Ordering::Relaxed) {
            if let Ok((mut s, _)) = port_l.accept() {
                let st = port_st.clone();
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                while let Ok(n) = r.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    match v["op"].as_str().unwrap() {
                        "hello" => {
                            let _ = writeln!(s, r#"{{"kind":"hello","version":1}}"#);
                        }
                        "instance_snapshot" => {
                            let _ = writeln!(
                                s,
                                r#"{{"kind":"instance_snapshot","instances":[{{"uid":50010,"owner":"alice","app_id":"org.atrium.game","persona":null,"jail_name":"app-org-atrium-game","jail_gen":101,"worker_jails":[]}},{{"uid":50011,"owner":"alice","app_id":"org.atrium.voice","persona":null,"jail_name":"app-org-atrium-voice","jail_gen":103,"worker_jails":[]}},{{"uid":50012,"owner":"alice","app_id":"org.atrium.navigator","persona":null,"jail_name":"app-org-atrium-navigator","jail_gen":104,"worker_jails":[]}}],"build_jails":[]}}"#
                            );
                        }
                        "govern_game_mode_rctl" => {
                            let j = v["jail_name"].as_str().unwrap().to_string();
                            st.lock().unwrap().effective_rctl_writebps.insert(j, 1);
                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                        }
                        "govern_game_mode_net_qos" => {
                            let j = v["jail_name"].as_str().unwrap().to_string();
                            st.lock().unwrap().dummynet_tiers.insert(j, "called".into());
                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                        }
                        _ => {
                            let _ = writeln!(s, r#"{{"kind":"ok"}}"#);
                        }
                    }
                    line.clear();
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    // Mock memfed
    let mem_l = UnixListener::bind(&memfed_sock).unwrap();
    mem_l.set_nonblocking(true).unwrap();
    let mem_st = state.clone();
    let mem_stop = stop.clone();
    let mem_t = std::thread::spawn(move || {
        while !mem_stop.load(Ordering::Relaxed) {
            if let Ok((mut s, _)) = mem_l.accept() {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                while !mem_stop.load(Ordering::Relaxed) {
                    match read_frame::<MemfedRequest, _>(&mut s) {
                        Ok(Some(MemfedRequest::SetTierWeights { lease_id, overrides, .. })) => {
                            let mut g = mem_st.lock().unwrap();
                            for o in &overrides {
                                g.memfed_overrides.insert(o.jail_name.clone(), o.weight);
                            }
                            let _ = write_frame(&mut s, &MemfedReply::Ok { lease_id, expires_in_ms: 8000, active_overrides: overrides.len() });
                        }
                        Ok(Some(MemfedRequest::ClearTierWeights { lease_id })) => {
                            mem_st.lock().unwrap().memfed_overrides.clear();
                            let _ = write_frame(&mut s, &MemfedReply::Cleared { lease_id });
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    // Mock choragusd (reports 50011; Curia keep_responsive adds 50012!)
    let cho_l = UnixListener::bind(&choragus_sock).unwrap();
    cho_l.set_nonblocking(true).unwrap();
    let cho_stop = stop.clone();
    let cho_t = std::thread::spawn(move || {
        while !cho_stop.load(Ordering::Relaxed) {
            if let Ok((mut s, _)) = cho_l.accept() {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                while !cho_stop.load(Ordering::Relaxed) {
                    match read_frame::<ChoragusRequest, _>(&mut s) {
                        Ok(Some(ChoragusRequest::QueryCompanions { owner, .. })) => {
                            let _ = write_frame(&mut s, &ChoragusReply::Companions { owner, companion_uids: vec![50_011] });
                        }
                        Ok(Some(ChoragusRequest::AcquireLease { lease_id, .. }))
                        | Ok(Some(ChoragusRequest::RefreshLease { lease_id, .. })) => {
                            let _ = write_frame(&mut s, &ChoragusReply::LeaseOk { lease_id, expires_in_ms: 8000, affected_streams: 1, target_fill_frames: 256 });
                        }
                        Ok(Some(ChoragusRequest::ReleaseLease { lease_id, .. })) => {
                            let _ = write_frame(&mut s, &ChoragusReply::Released { lease_id });
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    // Mock frescod
    let fre_l = UnixListener::bind(&frescod_sock).unwrap();
    fre_l.set_nonblocking(true).unwrap();
    let fre_st = state.clone();
    let fre_stop = stop.clone();
    let fre_t = std::thread::spawn(move || {
        while !fre_stop.load(Ordering::Relaxed) {
            if let Ok((mut s, _)) = fre_l.accept() {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                while !fre_stop.load(Ordering::Relaxed) {
                    match read_frame::<FrescodRequest, _>(&mut s) {
                        Ok(Some(FrescodRequest::KeepScreenOn { lease_id, .. })) => {
                            fre_st.lock().unwrap().frescod_keep_screen_on.insert(lease_id);
                            let _ = write_frame(&mut s, &FrescodReply::LeaseOk { lease_id, expires_in_ms: 8000 });
                        }
                        Ok(Some(FrescodRequest::ReleaseKeepScreenOn { lease_id })) => {
                            fre_st.lock().unwrap().frescod_keep_screen_on.remove(&lease_id);
                            let _ = write_frame(&mut s, &FrescodReply::Released { lease_id });
                        }
                        Ok(Some(FrescodRequest::SetGpuPriority { lease_id, u0_uid, u1_uids, worker_uids, .. })) => {
                            fre_st.lock().unwrap().frescod_gpu_priority.insert(lease_id, (u0_uid, u1_uids, worker_uids));
                            let _ = write_frame(&mut s, &FrescodReply::GpuPriorityOk { lease_id, expires_in_ms: 8000, updated_queues: 2 });
                        }
                        Ok(Some(FrescodRequest::ClearGpuPriority { lease_id })) => {
                            fre_st.lock().unwrap().frescod_gpu_priority.remove(&lease_id);
                            let _ = write_frame(&mut s, &FrescodReply::Released { lease_id });
                        }
                        Ok(Some(FrescodRequest::EvictBackgroundVram { .. })) => {
                            fre_st.lock().unwrap().frescod_vram_evictions += 1;
                            let _ = write_frame(&mut s, &FrescodReply::VramEvicted { freed_bytes: 1024, evicted_bos: 1, suspended_queues: 0 });
                        }
                        Ok(Some(FrescodRequest::QueryActivity | FrescodRequest::SetDisplayBlank { .. } | FrescodRequest::QueryIdleMs)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    // Mock praecod
    let pra_l = UnixListener::bind(&praeco_sock).unwrap();
    pra_l.set_nonblocking(true).unwrap();
    let pra_st = state.clone();
    let pra_stop = stop.clone();
    let pra_t = std::thread::spawn(move || {
        while !pra_stop.load(Ordering::Relaxed) {
            if let Ok((s, _)) = pra_l.accept() {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                let mut c = aqueduct::Connection::wrap(s).unwrap();
                while !pra_stop.load(Ordering::Relaxed) {
                    match c.recv_message() {
                        Ok(msg) if msg.op == PRAECO_OP_GAME_MODE_LEASE => {
                            let req: PraecoGameModeLeaseReq = postcard::from_bytes(&msg.payload).unwrap();
                            let mut g = pra_st.lock().unwrap();
                            g.praeco_leases.insert(req.owner.clone());
                            g.praeco_tier2_allows.insert(req.owner, req.tier2_allow);
                            let mut rep = vec![0u8];
                            rep.extend_from_slice(&req.lease_id.to_le_bytes());
                            let _ = c.send_message(aqueduct::classes::CLASS_NOTIFY, PRAECO_OP_GAME_MODE_LEASE, aqueduct::envelope::flag::IS_RESPONSE, &rep);
                        }
                        Ok(msg) if msg.op == PRAECO_OP_GAME_MODE_RELEASE => {
                            let req: PraecoGameModeReleaseReq = postcard::from_bytes(&msg.payload).unwrap();
                            pra_st.lock().unwrap().praeco_leases.remove(&req.owner);
                            let mut rep = vec![0u8];
                            rep.extend_from_slice(&req.lease_id.to_le_bytes());
                            let _ = c.send_message(aqueduct::classes::CLASS_NOTIFY, PRAECO_OP_GAME_MODE_RELEASE, aqueduct::envelope::flag::IS_RESPONSE, &rep);
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => continue,
                        Err(_) => break,
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let wm_listener = UnixListener::bind(&wm_sock).unwrap();
    let status_listener = UnixListener::bind(&status_sock).unwrap();
    let cfg = ServerConfig {
        wm_socket: wm_sock.clone(),
        status_socket: status_sock.clone(),
        registry_path,
        seat_path,
        lease: LeaseConfig {
            heartbeat_timeout: Duration::from_secs(2),
            focus_debounce: Duration::from_millis(400),
            downstream_ttl: Duration::from_secs(6),
            downstream_refresh: Duration::from_millis(300),
            throttle_other_users: false,
        },
    };
    let laminar_backend = MockLaminarBackend::new(5);
    let laminar_probe = laminar_backend.clone();
    let srv_stop = stop.clone();
    let port_sock_c = port_sock.clone();
    let choragus_sock_c = choragus_sock.clone();
    let srv = std::thread::spawn(move || {
        let id = SocketIdentityProvider {
            portcullis_sock: Some(port_sock_c.clone()),
            choragus_sock: choragus_sock_c.clone(),
        };
        let mut downstream = MultiDownstream::new();
        downstream.push(Box::new(PortcullisLeaseClient::new(port_sock_c)));
        downstream.push(Box::new(MemfedClient::new(memfed_sock)));
        downstream.push(Box::new(PraecodClient::new(praeco_sock)));
        downstream.push(Box::new(ChoragusdClient::new(choragus_sock_c)));
        downstream.push(Box::new(FrescodClient::new(frescod_sock)));
        downstream.push(Box::new(LaminarCtlClient::new(laminar_backend)));
        run_server_on_listeners(cfg, wm_listener, status_listener, &id, &mut downstream, srv_stop).unwrap();
    });

    let mut wm = UnixStream::connect(&wm_sock).unwrap();
    wm.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let req = WmLeaseRequest {
        lease_id: 902,
        focused_uid: 50_010,
        surface_id: 4,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Auto,
    };
    write_frame(&mut wm, &WmFrame::Acquire(req)).unwrap();
    let reply: WmReply = read_frame(&mut wm).unwrap().unwrap();
    assert!(matches!(reply, WmReply::Granted { lease_id: 902, .. }));

    {
        let st = state.lock().unwrap();
        // `background_io_shaping = false` and `background_net_shaping = false` suppressed both!
        assert_eq!(st.effective_rctl_writebps.get("app-org-atrium-navigator"), Some(&50_000_000));
        assert!(st.dummynet_tiers.is_empty());

        // `praeco_tier2_allows` carried ONLY `allowed = true` entries from `game-mode.toml`!
        assert_eq!(
            st.praeco_tier2_allows.get("alice"),
            Some(&vec![
                PraecoTier2Entry {
                    app_id: "org.atrium.calls".into(),
                    chime_only: false,
                },
                PraecoTier2Entry {
                    app_id: "org.atrium.alarms".into(),
                    chime_only: false,
                },
                PraecoTier2Entry {
                    app_id: "org.atrium.chat".into(),
                    chime_only: true,
                },
            ])
        );

        // `navigator` (50012) promoted into Tier U1 alongside `voice` (50011) on frescod & laminar!
        assert_eq!(
            st.frescod_gpu_priority.get(&902),
            Some(&(50_010, vec![50_011, 50_012], vec![]))
        );
        assert_eq!(st.frescod_vram_evictions, 1);
    }
    assert_eq!(
        laminar_probe.snapshot().weights.get("app-org-atrium-navigator"),
        Some(&LAMINAR_WEIGHT_TIER_U1)
    );

    // Explicitly close WM socket (EOF) -> fail-closed clear of GPU priority & keep-screen-on.
    drop(wm);
    std::thread::sleep(Duration::from_millis(250));
    {
        let st = state.lock().unwrap();
        assert!(st.frescod_keep_screen_on.is_empty());
        assert!(st.frescod_gpu_priority.is_empty());
    }

    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();
    port_t.join().unwrap();
    mem_t.join().unwrap();
    cho_t.join().unwrap();
    fre_t.join().unwrap();
    pra_t.join().unwrap();
}

#[test]
fn portcullis_error_reply_keeps_persistent_socket_open() {
    let dir = TempDir::new("port-persist");
    let port_sock = dir.path.join("port.sock");
    let listener = UnixListener::bind(&port_sock).unwrap();

    let accepts = Arc::new(AtomicU64::new(0));
    let eof_teardowns = Arc::new(AtomicU64::new(0));
    let active_ops = Arc::new(Mutex::new(Vec::<String>::new()));

    let acc_c = accepts.clone();
    let eof_c = eof_teardowns.clone();
    let ops_c = active_ops.clone();

    let srv = std::thread::spawn(move || {
        while let Ok((mut s, _)) = listener.accept() {
            let conn_no = acc_c.fetch_add(1, Ordering::Relaxed) + 1;
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            let mut held_any = false;
            loop {
                line.clear();
                match r.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        if held_any {
                            eof_c.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                    Ok(_) => {
                        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let op = v["op"].as_str().unwrap();
                        match op {
                            "hello" => {
                                writeln!(s, r#"{{"kind":"hello","version":1}}"#).unwrap();
                            }
                            "govern_game_mode_net_qos"
                                if v["jail_name"].as_str() == Some("system-fabrica-1") =>
                            {
                                writeln!(
                                    s,
                                    r#"{{"kind":"error","message":"policy denied: network.qos_no_routed_net"}}"#
                                )
                                .unwrap();
                            }
                            "govern_game_mode_rctl"
                            | "govern_game_mode_net_qos"
                            | "govern_clear_game_mode_rctl"
                            | "govern_clear_game_mode_net_qos" => {
                                held_any = true;
                                ops_c.lock().unwrap().push(format!(
                                    "c{conn_no}:{op}:{}",
                                    v["jail_name"].as_str().unwrap_or("")
                                ));
                                writeln!(s, r#"{{"kind":"ok"}}"#).unwrap();
                            }
                            _ => {
                                writeln!(s, r#"{{"kind":"error","message":"unknown"}}"#).unwrap();
                            }
                        }
                    }
                }
            }
            if conn_no == 1 {
                break;
            }
        }
    });

    let mut client = PortcullisLeaseClient::new(port_sock);
    let lease = FocusLease {
        lease_id: 77,
        owner: "alice".into(),
        persona: None,
        focused_uid: 50_010,
        game_jail: ("app-org-atrium-game".into(), 101),
        worker_jails: vec![],
        worker_uids: vec![],
        companion_uids: vec![],
        companion_jails: vec![],
        background_jails: vec![
            ("app-org-atrium-navigator".into(), 104),
            ("system-fabrica-1".into(), 501),
        ],
        tier2_allow: vec![],
        background_io_shaping: true,
        background_net_shaping: true,
        surface_id: 1,
        output_id: 1,
        profile: LeaseProfile::InteractiveRealtime,
        target_period_us: 8_333,
        activated_by: ActivationSource::Manual,
        ttl_ms: 8_000,
    };

    client.apply(&lease);
    assert_eq!(
        accepts.load(Ordering::Relaxed),
        1,
        "structured PortcullisResp::Error must not drop persistent socket"
    );
    assert_eq!(eof_teardowns.load(Ordering::Relaxed), 0);

    client.refresh(&lease);
    assert_eq!(accepts.load(Ordering::Relaxed), 1);
    assert_eq!(eof_teardowns.load(Ordering::Relaxed), 0);

    client.revoke(&lease);
    assert_eq!(accepts.load(Ordering::Relaxed), 1);

    drop(client);
    srv.join().unwrap();
    assert_eq!(eof_teardowns.load(Ordering::Relaxed), 1);

    let ops = active_ops.lock().unwrap();
    assert!(ops.contains(&"c1:govern_game_mode_net_qos:app-org-atrium-game".to_string()));
    assert!(ops.contains(&"c1:govern_game_mode_rctl:app-org-atrium-navigator".to_string()));
    assert!(ops.contains(&"c1:govern_game_mode_rctl:system-fabrica-1".to_string()));
    assert!(ops.contains(&"c1:govern_clear_game_mode_net_qos:app-org-atrium-game".to_string()));
}
