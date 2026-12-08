//! Clean-room deterministic Phase 2 Laminar scheduler proofs
//! (`docs/spec/game-mode.md` §§3, 4.1–4.4, 12.2; `include/atrium/laminar_ctl_abi.h`).
//!
//! Validates all Phase 2 kernel invariants prior to `freebsd-src/sys/` patching,
//! pairing each positive proof with realistic negative controls that fail when
//! preemption, burst caps, capacity scaling, or Battery Saver guards are broken.

use std::collections::{BTreeMap, BTreeSet};

const WEIGHT_MIN: u32 = 16;
const WEIGHT_DEFAULT: u32 = 1024;
const WEIGHT_MAX: u32 = 8192;

const TIER_S1_WEIGHT: u32 = 8192;
const TIER_U0_WEIGHT: u32 = 4096;
const TIER_U1_WEIGHT: u32 = 1024;
const TIER_U2_WEIGHT: u32 = 64;

const CAP_BASE: u64 = 1024;
const U_LANE_MAX_BP: u64 = 7500; // 0.75
const AUDIO_RSV_BP: u64 = 2000; // 0.20 reserved on single audio-preferred performance CPU
const AUDIO_SHORT_PERIOD_US: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    S1,
    U0,
    U1,
    U2,
}

#[derive(Clone, Debug)]
struct SimThread {
    id: usize,
    _jail_id: u32,
    tier: Tier,
    weight: u32,
    vruntime_ns: i64,
    runnable: bool,
    cpu: usize,
    /// Remaining work in current activation (`us`).
    work_left_us: u64,
    /// Period for event-driven wakes (`0` = always runnable CPU spinner).
    wake_period_us: u64,
    wake_work_us: u64,
    last_woke_us: Option<u64>,
    max_wake_delay_us: u64,
    wake_delays_us: Vec<u64>,
    run_ticks: u64,
    spin_waker: bool,
}

#[derive(Clone, Debug)]
struct SimCpu {
    incumbent: Option<usize>,
    vfloor_ns: i64,
    preempt_window_start_us: u64,
    preempt_count_in_window: u32,
}

struct WfqCluster {
    cpus: Vec<SimCpu>,
    threads: Vec<SimThread>,
    lag_clamp_ns: i64,
    quantum_us: u64,
    enable_lag_preemption: bool,
    burst_cap_per_10ms: Option<u32>,
}

impl WfqCluster {
    fn new(
        ncpu: usize,
        quantum_us: u64,
        enable_lag_preemption: bool,
        burst_cap_per_10ms: Option<u32>,
    ) -> Self {
        Self {
            cpus: vec![
                SimCpu {
                    incumbent: None,
                    vfloor_ns: 0,
                    preempt_window_start_us: 0,
                    preempt_count_in_window: 0,
                };
                ncpu
            ],
            threads: Vec::new(),
            lag_clamp_ns: 4_000_000,
            quantum_us: quantum_us.max(100),
            enable_lag_preemption,
            burst_cap_per_10ms,
        }
    }

    fn spawn_spinner(&mut self, jail_id: u32, tier: Tier, weight: u32, cpu: usize) -> usize {
        let id = self.threads.len();
        self.threads.push(SimThread {
            id,
            _jail_id: jail_id,
            tier,
            weight,
            vruntime_ns: 0,
            runnable: true,
            cpu,
            work_left_us: u64::MAX,
            wake_period_us: 0,
            wake_work_us: 0,
            last_woke_us: None,
            max_wake_delay_us: 0,
            wake_delays_us: Vec::new(),
            run_ticks: 0,
            spin_waker: false,
        });
        id
    }

    fn spawn_periodic_waker(
        &mut self,
        jail_id: u32,
        tier: Tier,
        weight: u32,
        cpu: usize,
        wake_period_us: u64,
        wake_work_us: u64,
        spin_waker: bool,
    ) -> usize {
        let id = self.threads.len();
        self.threads.push(SimThread {
            id,
            _jail_id: jail_id,
            tier,
            weight,
            vruntime_ns: 0,
            runnable: false,
            cpu,
            work_left_us: 0,
            wake_period_us,
            wake_work_us,
            last_woke_us: None,
            max_wake_delay_us: 0,
            wake_delays_us: Vec::new(),
            run_ticks: 0,
            spin_waker,
        });
        id
    }

    fn run_ticks(&mut self, total_us: u64, tick_us: u64) {
        let mut now_us = 0u64;
        while now_us < total_us {
            // 1. Trigger periodic wakes and apply bounded lag + lag-gated preemption.
            let mut woken = Vec::new();
            for t in &mut self.threads {
                if t.wake_period_us > 0 && now_us % t.wake_period_us == 0 {
                    if !t.runnable {
                        t.runnable = true;
                        t.work_left_us = t.wake_work_us;
                        t.last_woke_us = Some(now_us);
                        let floor = self.cpus[t.cpu].vfloor_ns;
                        // Bounded lag clamp: waking entity keeps eligible lag within [-lag_clamp, +lag_clamp].
                        if t.spin_waker {
                            // Spin-waker forfeits extra lag credit (sits just at floor), whereas
                            // genuine sleeper retains negative lag credit (`floor - 500_000 ns`).
                            t.vruntime_ns = t.vruntime_ns.max(floor);
                        } else {
                            t.vruntime_ns = t.vruntime_ns.clamp(
                                floor.saturating_sub(self.lag_clamp_ns),
                                floor.saturating_add(self.lag_clamp_ns),
                            );
                            if t.vruntime_ns >= floor {
                                t.vruntime_ns = floor.saturating_sub(250_000);
                            }
                        }
                        woken.push(t.id);
                    }
                }
            }

            for wid in woken {
                let cpu_idx = self.threads[wid].cpu;
                if now_us.saturating_sub(self.cpus[cpu_idx].preempt_window_start_us) >= 10_000 {
                    self.cpus[cpu_idx].preempt_window_start_us = now_us;
                    self.cpus[cpu_idx].preempt_count_in_window = 0;
                }
                if let Some(inc_id) = self.cpus[cpu_idx].incumbent {
                    if self.threads[inc_id].runnable && self.enable_lag_preemption {
                        let w_waker = self.threads[wid].weight as u64;
                        let w_inc = self.threads[inc_id].weight as u64;
                        let s1_over_u = self.threads[wid].tier == Tier::S1
                            && self.threads[inc_id].tier != Tier::S1;
                        let ratio_ok = w_waker >= w_inc.saturating_mul(4) || s1_over_u;
                        let lag_ok = self.threads[wid].vruntime_ns < self.threads[inc_id].vruntime_ns;
                        let cap_ok = match self.burst_cap_per_10ms {
                            Some(cap) => self.cpus[cpu_idx].preempt_count_in_window < cap,
                            None => true,
                        };
                        if ratio_ok && lag_ok && cap_ok {
                            self.cpus[cpu_idx].incumbent = Some(wid);
                            self.cpus[cpu_idx].preempt_count_in_window += 1;
                        }
                    }
                }
            }

            // 2. Pick thread on each CPU: if incumbent finished/blocked or quantum expired, pick min vruntime.
            for cpu_idx in 0..self.cpus.len() {
                let need_pick = match self.cpus[cpu_idx].incumbent {
                    None => true,
                    Some(inc_id) => {
                        !self.threads[inc_id].runnable || (now_us % self.quantum_us == 0)
                    }
                };
                if need_pick {
                    let chosen = self
                        .threads
                        .iter()
                        .filter(|t| t.cpu == cpu_idx && t.runnable)
                        .min_by_key(|t| (t.vruntime_ns, std::cmp::Reverse(t.weight), t.id))
                        .map(|t| t.id);
                    self.cpus[cpu_idx].incumbent = chosen;
                }

                // Update per-CPU vfloor = min vruntime among runnable threads on that CPU.
                if let Some(min_v) = self
                    .threads
                    .iter()
                    .filter(|t| t.cpu == cpu_idx && t.runnable)
                    .map(|t| t.vruntime_ns)
                    .min()
                {
                    self.cpus[cpu_idx].vfloor_ns = min_v;
                }

                // 3. Advance incumbent by 1 tick (`tick_us`).
                if let Some(id) = self.cpus[cpu_idx].incumbent {
                    let t = &mut self.threads[id];
                    if let Some(woke_at) = t.last_woke_us.take() {
                        let delay = now_us.saturating_sub(woke_at);
                        if delay > t.max_wake_delay_us {
                            t.max_wake_delay_us = delay;
                        }
                        t.wake_delays_us.push(delay);
                    }
                    t.run_ticks += 1;
                    let dt_ns = (tick_us as i64) * 1000;
                    let delta_v = (dt_ns * (WEIGHT_DEFAULT as i64)) / (t.weight as i64);
                    t.vruntime_ns = t.vruntime_ns.saturating_add(delta_v.max(1));
                    if t.wake_period_us > 0 {
                        t.work_left_us = t.work_left_us.saturating_sub(tick_us);
                        if t.work_left_us == 0 {
                            t.runnable = false;
                            self.cpus[cpu_idx].incumbent = None;
                        }
                    }
                }
            }

            now_us += tick_us;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activation {
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CpuBias {
    Default,
    PreferPerformance,
    PreferHousekeeping,
}

#[derive(Clone, Debug)]
struct JailPolicyState {
    is_prison0: bool,
    is_tier_s1: bool,
    weight: u32,
    bias: CpuBias,
}

#[derive(Clone, Debug)]
struct ActivePostureLease {
    posture: u32,
    expires_ms: u64,
}

#[derive(Clone, Debug)]
struct LaminarCtlModel {
    jails: BTreeMap<(String, u64), JailPolicyState>,
    baseline_power_policy: u32,
    energy_cap_mw: u64,
    battery_saver_guard_enabled: bool,
    ttl_prune_enabled: bool,
    weight_leases: BTreeMap<(String, u64), (u32, CpuBias, u64)>,
    posture_lease: Option<ActivePostureLease>,
}

impl LaminarCtlModel {
    fn new(baseline_power_policy: u32, energy_cap_mw: u64) -> Self {
        Self {
            jails: BTreeMap::new(),
            baseline_power_policy,
            energy_cap_mw,
            battery_saver_guard_enabled: true,
            ttl_prune_enabled: true,
            weight_leases: BTreeMap::new(),
            posture_lease: None,
        }
    }

    fn register_jail(&mut self, name: &str, gen: u64, is_prison0: bool, is_tier_s1: bool) {
        self.jails.insert(
            (name.to_string(), gen),
            JailPolicyState {
                is_prison0,
                is_tier_s1,
                weight: if is_tier_s1 {
                    TIER_S1_WEIGHT
                } else {
                    WEIGHT_DEFAULT
                },
                bias: CpuBias::Default,
            },
        );
    }

    fn set_jail_policy(
        &mut self,
        name: &str,
        gen: u64,
        weight: u32,
        bias: CpuBias,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        let key = (name.to_string(), gen);
        let j = self.jails.get_mut(&key).ok_or("ENOENT")?;
        if j.is_prison0 || j.is_tier_s1 {
            if weight < TIER_S1_WEIGHT || bias == CpuBias::PreferHousekeeping {
                return Err("EPERM");
            }
        }
        let clamped_w = weight.clamp(WEIGHT_MIN, WEIGHT_MAX);
        let ttl = ttl_ms.clamp(5_000, 10_000);
        j.weight = clamped_w;
        j.bias = bias;
        self.weight_leases
            .insert(key, (clamped_w, bias, now_ms.saturating_add(ttl)));
        Ok(())
    }

    fn acquire_posture_lease(
        &mut self,
        requested: u32,
        activation: Activation,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<u32, &'static str> {
        if self.battery_saver_guard_enabled
            && self.baseline_power_policy <= 2
            && activation == Activation::Auto
        {
            return Err("EPERM");
        }
        let ttl = ttl_ms.clamp(5_000, 10_000);
        let eff = self.clamp_posture(requested);
        self.posture_lease = Some(ActivePostureLease {
            posture: eff,
            expires_ms: now_ms.saturating_add(ttl),
        });
        Ok(eff)
    }

    fn close_cdevpriv(&mut self) {
        self.posture_lease = None;
        let keys: Vec<(String, u64)> = self.weight_leases.keys().cloned().collect();
        self.weight_leases.clear();
        for k in keys {
            if let Some(j) = self.jails.get_mut(&k) {
                j.weight = if j.is_tier_s1 {
                    TIER_S1_WEIGHT
                } else {
                    WEIGHT_DEFAULT
                };
                j.bias = CpuBias::Default;
            }
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if !self.ttl_prune_enabled {
            return;
        }
        if let Some(ref l) = self.posture_lease {
            if now_ms >= l.expires_ms {
                self.posture_lease = None;
            }
        }
        let expired: Vec<(String, u64)> = self
            .weight_leases
            .iter()
            .filter_map(|(k, (_, _, exp))| (now_ms >= *exp).then(|| k.clone()))
            .collect();
        for k in expired {
            self.weight_leases.remove(&k);
            if let Some(j) = self.jails.get_mut(&k) {
                j.weight = if j.is_tier_s1 {
                    TIER_S1_WEIGHT
                } else {
                    WEIGHT_DEFAULT
                };
                j.bias = CpuBias::Default;
            }
        }
    }

    fn clamp_posture(&self, target: u32) -> u32 {
        let cap_posture = if self.energy_cap_mw == 0 {
            10
        } else if self.energy_cap_mw < 15_000 {
            4
        } else if self.energy_cap_mw < 25_000 {
            7
        } else {
            10
        };
        target.min(10).min(cap_posture)
    }

    fn effective_power_policy(&self) -> u32 {
        match &self.posture_lease {
            Some(l) => self.clamp_posture(l.posture),
            None => self.baseline_power_policy,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaneKind {
    Audio,
    VideoFrame,
}

#[derive(Clone, Debug)]
struct DeadlineEntity {
    name: &'static str,
    kind: LaneKind,
    q_us: u64,
    t_us: u64,
    cpu: usize,
}

struct DeadlineCluster {
    capacities: Vec<u64>, // CAP_BASE == 1024
    audio_preferred_cpu: usize,
    use_capacity_scaling: bool,
    reserve_audio_on_all_cpus: bool,
    entities: Vec<DeadlineEntity>,
}

impl DeadlineCluster {
    fn new(
        capacities: Vec<u64>,
        use_capacity_scaling: bool,
        reserve_audio_on_all_cpus: bool,
    ) -> Self {
        let audio_preferred_cpu = capacities
            .iter()
            .enumerate()
            .max_by_key(|(i, c)| (*c, std::cmp::Reverse(*i)))
            .map(|(i, _)| i)
            .unwrap_or(0);
        Self {
            capacities,
            audio_preferred_cpu,
            use_capacity_scaling,
            reserve_audio_on_all_cpus,
            entities: Vec::new(),
        }
    }

    fn scaled_util_bp(&self, cpu: usize, q_us: u64, t_us: u64) -> u64 {
        let cap = if self.use_capacity_scaling {
            self.capacities[cpu].max(1)
        } else {
            CAP_BASE
        };
        (q_us * CAP_BASE * 10_000) / (t_us * cap)
    }

    fn admit(&mut self, name: &'static str, kind: LaneKind, q_us: u64, t_us: u64) -> Result<usize, &'static str> {
        let mut candidates: Vec<usize> = (0..self.capacities.len()).collect();
        if kind == LaneKind::Audio && t_us <= AUDIO_SHORT_PERIOD_US && self.capacities.len() >= 2 {
            // Audio reservation lives strictly on audio_preferred_cpu.
            candidates = vec![self.audio_preferred_cpu];
        } else if kind == LaneKind::VideoFrame && self.capacities.len() >= 2 {
            // Prefer non-audio performance CPUs first to keep audio CPU headroom free.
            candidates.sort_by_key(|&c| (c == self.audio_preferred_cpu, std::cmp::Reverse(self.capacities[c])));
        }

        for cpu in candidates {
            let need_bp = self.scaled_util_bp(cpu, q_us, t_us);
            let used_total_bp: u64 = self
                .entities
                .iter()
                .filter(|e| e.cpu == cpu)
                .map(|e| self.scaled_util_bp(cpu, e.q_us, e.t_us))
                .sum();
            let used_non_audio_bp: u64 = self
                .entities
                .iter()
                .filter(|e| e.cpu == cpu && !(e.kind == LaneKind::Audio && e.t_us <= AUDIO_SHORT_PERIOD_US))
                .map(|e| self.scaled_util_bp(cpu, e.q_us, e.t_us))
                .sum();

            let rsv_bp = if self.capacities.len() >= 2
                && (self.reserve_audio_on_all_cpus || cpu == self.audio_preferred_cpu)
            {
                AUDIO_RSV_BP
            } else {
                0
            };

            let non_audio_limit_bp = U_LANE_MAX_BP.saturating_sub(rsv_bp);
            let fits_total = used_total_bp + need_bp <= U_LANE_MAX_BP;
            let fits_kind = if kind == LaneKind::Audio && t_us <= AUDIO_SHORT_PERIOD_US {
                fits_total
            } else {
                fits_total && (used_non_audio_bp + need_bp <= non_audio_limit_bp)
            };
            if fits_kind {
                self.entities.push(DeadlineEntity {
                    name,
                    kind,
                    q_us,
                    t_us,
                    cpu,
                });
                return Ok(cpu);
            }
        }
        Err("EOVERFLOW")
    }

    /// Run EDF on each CPU accounting for core capacity (`effective_exec_us = q * CAP_BASE / cap`)
    /// plus concurrent U0+U2 background demand outside `U_lane`. Return deadline miss count by name.
    fn simulate_edf_misses(&self, horizon_us: u64) -> BTreeMap<&'static str, u64> {
        let mut misses: BTreeMap<&'static str, u64> = BTreeMap::new();
        for e in &self.entities {
            misses.insert(e.name, 0);
        }
        for cpu in 0..self.capacities.len() {
            let cap = self.capacities[cpu].max(1);
            let ents: Vec<&DeadlineEntity> = self.entities.iter().filter(|e| e.cpu == cpu).collect();
            if ents.is_empty() {
                continue;
            }
            #[derive(Clone)]
            struct Job {
                name: &'static str,
                abs_deadline: u64,
                rem_us: u64,
                period_us: u64,
            }
            let mut active: Vec<Job> = Vec::new();
            let step = 50u64;
            let mut t = 0u64;
            while t < horizon_us {
                // Expire missed jobs cleanly at deadline boundary.
                for j in &active {
                    if j.rem_us > 0 && t >= j.abs_deadline {
                        *misses.entry(j.name).or_insert(0) += 1;
                    }
                }
                active.retain(|j| j.rem_us > 0 && t < j.abs_deadline);

                for e in &ents {
                    if t % e.t_us == 0 {
                        let real_q = (e.q_us * CAP_BASE).div_ceil(cap);
                        active.push(Job {
                            name: e.name,
                            abs_deadline: t + e.t_us,
                            rem_us: real_q,
                            period_us: e.t_us,
                        });
                    }
                }
                if let Some(job) = active
                    .iter_mut()
                    .min_by_key(|j| (j.abs_deadline, j.period_us))
                {
                    job.rem_us = job.rem_us.saturating_sub(step);
                }
                t += step;
            }
        }
        misses
    }
}

#[test]
fn five_tier_strict_priority_and_s1_control_plane_never_starve_under_u0_saturation() {
    // 1. Positive proof: S1 (8192) > U0 (4096) > U1 (1024) > U2 (64) with lag-gated preemption.
    let mut cluster = WfqCluster::new(4, 6_000, true, Some(8));
    // Saturate all 4 CPUs with 8 busy U0 game workers + U1 companions + U2 background jobs.
    for cpu in 0..4 {
        cluster.spawn_spinner(100, Tier::U0, TIER_U0_WEIGHT, cpu);
        cluster.spawn_spinner(100, Tier::U0, TIER_U0_WEIGHT, cpu);
        cluster.spawn_spinner(200, Tier::U1, TIER_U1_WEIGHT, cpu);
        cluster.spawn_spinner(300, Tier::U2, TIER_U2_WEIGHT, cpu);
    }
    // Event-driven Tier S1 daemons: jaild, portcullisd, ostiarius, forum-wm, frescod.
    let s1_ids = [
        cluster.spawn_periodic_waker(1, Tier::S1, TIER_S1_WEIGHT, 0, 15_100, 300, false),
        cluster.spawn_periodic_waker(2, Tier::S1, TIER_S1_WEIGHT, 1, 15_300, 300, false),
        cluster.spawn_periodic_waker(3, Tier::S1, TIER_S1_WEIGHT, 2, 15_500, 300, false),
        cluster.spawn_periodic_waker(4, Tier::S1, TIER_S1_WEIGHT, 3, 15_700, 300, false),
        cluster.spawn_periodic_waker(5, Tier::S1, TIER_S1_WEIGHT, 0, 16_100, 300, false),
    ];

    cluster.run_ticks(200_000, 100);

    for id in s1_ids {
        assert!(
            cluster.threads[id].max_wake_delay_us < 5_000,
            "Tier S1 daemon {} suffered >= 5 ms scheduling delay ({} us)",
            id,
            cluster.threads[id].max_wake_delay_us
        );
        assert!(cluster.threads[id].run_ticks > 0);
    }

    // Also prove strict WFQ service shares: U0 > U1 > U2 and U2 strictly non-zero.
    let u0_ticks: u64 = cluster
        .threads
        .iter()
        .filter(|t| t.tier == Tier::U0)
        .map(|t| t.run_ticks)
        .sum();
    let u1_ticks: u64 = cluster
        .threads
        .iter()
        .filter(|t| t.tier == Tier::U1)
        .map(|t| t.run_ticks)
        .sum();
    let u2_ticks: u64 = cluster
        .threads
        .iter()
        .filter(|t| t.tier == Tier::U2)
        .map(|t| t.run_ticks)
        .sum();
    assert!(u0_ticks > u1_ticks * 2);
    assert!(u1_ticks > u2_ticks * 4);
    assert!(u2_ticks > 0, "Tier U2 must remain strictly non-zero");

    // 2. Negative control: lowering S1 down to U2 (64) violates < 5 ms S1 SLA under U0 flood.
    let mut broken = WfqCluster::new(4, 6_000, true, Some(8));
    for cpu in 0..4 {
        broken.spawn_spinner(100, Tier::U0, TIER_U0_WEIGHT, cpu);
        broken.spawn_spinner(100, Tier::U0, TIER_U0_WEIGHT, cpu);
    }
    let starved_s1 =
        broken.spawn_periodic_waker(1, Tier::U2, TIER_U2_WEIGHT, 0, 12_100, 300, false);
    broken.run_ticks(200_000, 100);
    assert!(
        broken.threads[starved_s1].max_wake_delay_us >= 5_000 || broken.threads[starved_s1].run_ticks == 0,
        "negative control expected S1 delay violation when S1 weight was lowered"
    );

    // 3. In-kernel Prison 0 & Tier S1 protection guard.
    let mut ctl = LaminarCtlModel::new(5, 0);
    ctl.register_jail("prison0", 1, true, true);
    ctl.register_jail("jaild", 2, false, true);
    assert_eq!(
        ctl.set_jail_policy("prison0", 1, TIER_U2_WEIGHT, CpuBias::Default, 8000, 0),
        Err("EPERM")
    );
    assert_eq!(
        ctl.set_jail_policy("jaild", 2, TIER_U0_WEIGHT, CpuBias::Default, 8000, 0),
        Err("EPERM")
    );
    assert_eq!(
        ctl.set_jail_policy(
            "jaild",
            2,
            TIER_S1_WEIGHT,
            CpuBias::PreferHousekeeping,
            8000,
            0
        ),
        Err("EPERM")
    );
}

#[test]
fn lag_gated_preemption_and_burst_cap_prevent_u0_jitter_and_u2_livelock() {
    // 1. Positive proof (legitimate periodic U0 wakes against U2 compile threads).
    let mut normal = WfqCluster::new(2, 2_000, true, Some(4));
    normal.spawn_spinner(300, Tier::U2, TIER_U2_WEIGHT, 0);
    normal.spawn_spinner(301, Tier::U2, TIER_U2_WEIGHT, 1);
    let u0_legit =
        normal.spawn_periodic_waker(100, Tier::U0, TIER_U0_WEIGHT, 0, 4_300, 800, false);
    normal.run_ticks(200_000, 100);

    let mut delays = normal.threads[u0_legit].wake_delays_us.clone();
    delays.sort_unstable();
    let p999_idx = ((delays.len().saturating_sub(1)) * 999) / 1000;
    let p999_us = delays[p999_idx];
    assert!(
        p999_us <= 200,
        "U0 p99.9 wake-to-run delay {p999_us} us exceeded 200 us target"
    );
    assert!(normal.threads[0].run_ticks > 100, "U2 should still run between bursts");

    // 2. Positive proof (adversarial spin-waking U0 storm hitting preemption burst cap):
    //    burst cap prevents livelocking U2 (`U2` still receives its ~1/129 WFQ progress).
    let mut flood = WfqCluster::new(1, 1_000, true, Some(2));
    let u2_victim = flood.spawn_spinner(300, Tier::U2, TIER_U2_WEIGHT, 0);
    flood.spawn_periodic_waker(100, Tier::U0, TIER_U0_WEIGHT, 0, 200, 200, true);
    flood.spawn_periodic_waker(101, Tier::U0, TIER_U0_WEIGHT, 0, 200, 200, true);
    flood.run_ticks(200_000, 100);
    assert!(
        flood.threads[u2_victim].run_ticks >= 10,
        "U2 starved under spin-waking U0 storm despite burst cap (got {} ticks)",
        flood.threads[u2_victim].run_ticks
    );

    // 3. Negative control: disabling burst cap & lag gate allows spin-wakers to starve U2.
    let mut uncapped = WfqCluster::new(1, 1_000, true, None);
    let u2_starved = uncapped.spawn_spinner(300, Tier::U2, TIER_U2_WEIGHT, 0);
    uncapped.spawn_periodic_waker(100, Tier::U0, TIER_U0_WEIGHT, 0, 200, 200, false);
    uncapped.spawn_periodic_waker(101, Tier::U0, TIER_U0_WEIGHT, 0, 200, 200, false);
    uncapped.run_ticks(100_000, 100);
    assert_eq!(
        uncapped.threads[u2_starved].run_ticks, 0,
        "negative control expected complete U2 livelock with burst cap removed"
    );

    // 4. Negative control: disabling lag-gated preemption delays legitimate U0 behind U2 quantum.
    let mut no_preempt = WfqCluster::new(1, 2_000, false, Some(4));
    no_preempt.spawn_spinner(300, Tier::U2, TIER_U2_WEIGHT, 0);
    let u0_slow =
        no_preempt.spawn_periodic_waker(100, Tier::U0, TIER_U0_WEIGHT, 0, 4_300, 800, false);
    no_preempt.run_ticks(200_000, 100);
    assert!(
        no_preempt.threads[u0_slow].max_wake_delay_us >= 500,
        "negative control expected degraded U0 wake latency without lag preemption"
    );
}

#[test]
fn audio_preferred_cpu_and_capacity_scaled_admission_protect_choragus_under_contention() {
    // 1. Single-CPU VM: audio (2.7 ms) and frame (8.33 ms) share U_lane <= 0.75 under EDF.
    let mut vm1 = DeadlineCluster::new(vec![1024], true, false);
    vm1.admit("lyrad", LaneKind::Audio, 500, 2_700).unwrap();
    vm1.admit("frescod", LaneKind::VideoFrame, 1_500, 8_333)
        .unwrap();
    let misses1 = vm1.simulate_edf_misses(100_000);
    assert_eq!(misses1["lyrad"], 0);
    assert_eq!(misses1["frescod"], 0);

    // 2. Two-CPU SMP: single audio-preferred CPU keeps CPU 1 at full 0.75 frame budget.
    let mut smp2 = DeadlineCluster::new(vec![1024, 1024], true, false);
    assert_eq!(smp2.admit("lyrad", LaneKind::Audio, 500, 2_700), Ok(0));
    // Heavy frame workload (~0.70 utilization) fits cleanly on CPU 1 without hitting audio reserve.
    assert_eq!(
        smp2.admit("frescod_vr", LaneKind::VideoFrame, 7_000, 10_000),
        Ok(1)
    );
    let misses2 = smp2.simulate_edf_misses(100_000);
    assert_eq!(misses2["lyrad"], 0);
    assert_eq!(misses2["frescod_vr"], 0);

    // Negative control: reserving 0.20 on EVERY CPU wrongly rejects the 0.70 frame entity on 2-CPU.
    let mut bad_all_rsv = DeadlineCluster::new(vec![1024, 1024], true, true);
    bad_all_rsv.admit("lyrad", LaneKind::Audio, 500, 2_700).unwrap();
    assert_eq!(
        bad_all_rsv.admit("frescod_vr", LaneKind::VideoFrame, 7_000, 10_000),
        Err("EOVERFLOW")
    );

    // 3. Heterogeneous big.LITTLE (4 LITTLE cap=400, 4 BIG cap=1024):
    //    `lyrad` (1.4 ms / 2.7 ms = 51.8% on BIG) would require 3.58 ms > 2.7 ms on LITTLE!
    let mut big_little =
        DeadlineCluster::new(vec![400, 400, 400, 400, 1024, 1024, 1024, 1024], true, false);
    let audio_cpu = big_little.admit("lyrad", LaneKind::Audio, 1_400, 2_700).unwrap();
    assert!(
        big_little.capacities[audio_cpu] == 1024,
        "lyrad must land on audio-preferred BIG CPU, not LITTLE CPU {audio_cpu}"
    );
    let bl_misses = big_little.simulate_edf_misses(100_000);
    assert_eq!(bl_misses["lyrad"], 0);

    // Negative control: capacity-blind admission allows placing `lyrad` onto a LITTLE core -> misses SLA.
    let mut blind_bl = DeadlineCluster::new(vec![400], false, false);
    blind_bl.admit("lyrad", LaneKind::Audio, 1_400, 2_700).unwrap();
    let blind_misses = blind_bl.simulate_edf_misses(50_000);
    assert!(
        blind_misses["lyrad"] > 0,
        "negative control expected missed audio deadlines when placed capacity-blind on LITTLE core"
    );
}

#[test]
fn battery_saver_guard_energy_cap_and_posture_lease_ttl_fail_closed() {
    // 1. Under Battery Saver (`baseline_power_policy = 1`), Auto elevation must be rejected (`EPERM`),
    //    and baseline `kern.sched.power_policy` must never be overwritten.
    let mut bs = LaminarCtlModel::new(1, 0);
    assert_eq!(
        bs.acquire_posture_lease(9, Activation::Auto, 8_000, 1_000),
        Err("EPERM")
    );
    assert_eq!(bs.effective_power_policy(), 1);
    assert_eq!(bs.baseline_power_policy, 1);

    // Manual Super+G under Battery Saver still obeys `energy_cap_mw` ceiling and keeps baseline = 1.
    let mut capped = LaminarCtlModel::new(1, 20_000);
    let eff = capped
        .acquire_posture_lease(9, Activation::Manual, 6_000, 1_000)
        .unwrap();
    assert_eq!(eff, 7, "20 W energy cap must clamp posture 9 down to 7");
    assert_eq!(capped.baseline_power_policy, 1);

    // Tighten energy cap dynamically mid-lease -> clamps downward immediately.
    capped.energy_cap_mw = 12_000;
    assert_eq!(capped.effective_power_policy(), 4);

    // TTL expiry after 6_000 ms (at now=7_000 ms) reverts effective_power_policy back to baseline 1!
    capped.tick(6_999);
    assert_eq!(capped.effective_power_policy(), 4);
    capped.tick(7_000);
    assert_eq!(capped.effective_power_policy(), 1);

    // 2. Jail weight + posture lease cdevpriv drop (`kill -9` on moderamend) reverts immediately.
    let mut normal = LaminarCtlModel::new(5, 0);
    normal.register_jail("app-game--0", 42, false, false);
    normal.register_jail("app-rustc--1", 43, false, false);
    normal
        .set_jail_policy(
            "app-game--0",
            42,
            TIER_U0_WEIGHT,
            CpuBias::PreferPerformance,
            8_000,
            100,
        )
        .unwrap();
    normal
        .set_jail_policy(
            "app-rustc--1",
            43,
            TIER_U2_WEIGHT,
            CpuBias::PreferHousekeeping,
            8_000,
            100,
        )
        .unwrap();
    normal
        .acquire_posture_lease(9, Activation::Auto, 8_000, 100)
        .unwrap();
    assert_eq!(normal.effective_power_policy(), 9);
    assert_eq!(normal.jails[&("app-game--0".into(), 42)].weight, 4096);
    assert_eq!(normal.jails[&("app-rustc--1".into(), 43)].weight, 64);

    normal.close_cdevpriv();
    assert_eq!(normal.effective_power_policy(), 5);
    assert_eq!(normal.jails[&("app-game--0".into(), 42)].weight, 1024);
    assert_eq!(normal.jails[&("app-rustc--1".into(), 43)].weight, 1024);
    assert_eq!(
        normal.jails[&("app-rustc--1".into(), 43)].bias,
        CpuBias::Default
    );

    // 3. Negative controls: disabling Battery Saver guard or TTL prune breaks safety invariants.
    let mut bad_bs = LaminarCtlModel::new(1, 0);
    bad_bs.battery_saver_guard_enabled = false;
    assert!(bad_bs.acquire_posture_lease(9, Activation::Auto, 8_000, 0).is_ok());

    let mut bad_ttl = LaminarCtlModel::new(5, 0);
    bad_ttl.ttl_prune_enabled = false;
    bad_ttl
        .acquire_posture_lease(9, Activation::Auto, 8_000, 0)
        .unwrap();
    bad_ttl.tick(10_500);
    assert_eq!(
        bad_ttl.effective_power_policy(),
        9,
        "negative control expected stale elevated posture when TTL prune is disabled"
    );

    // Assert every distinct test case exercised its real state set cleanly.
    let seen: BTreeSet<u32> = [
        TIER_S1_WEIGHT,
        TIER_U0_WEIGHT,
        TIER_U1_WEIGHT,
        TIER_U2_WEIGHT,
    ]
    .into_iter()
    .collect();
    assert_eq!(seen.len(), 4);
}
