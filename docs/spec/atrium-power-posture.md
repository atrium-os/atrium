# Atrium unified power posture — one knob across CPU / GPU / display

> **Status:** Phases 0–3 implemented 2026-06-22 (engine tier deterministic + tested,
> kernel federation interface + driver ABI in place); live in-VM verify (Phase 4)
> pending a kernel + 3-kmod rebuild. Unifies the CPU power-posture knob
> (`kern.sched.laminar.power_policy`) and the cross-device energy cap
> (`kern.sched.energy_cap_mw` + `water_fill`) into one coherent control across the
> three federated members (`cpu`, `gpu0`, `display0`). Builds on
> [`atrium-scheduler-federation.md`](atrium-scheduler-federation.md) and
> [`energy-policy.md`](energy-policy.md).

## 1. The problem

Two power knobs exist and do not compose:

- **`power_policy` (0..10, powersave/balanced/performance)** maps to a table that
  shapes the **CPU** parking + DVFS controllers. CPU-scoped.
- **`energy_cap_mw`** is a hard power ceiling that `water_fill` splits across the
  three energy-federation members (each declares demand, obeys a budget grant).

So "performance mode" today means only "CPU pinned high, don't park" — it does not
tell the GPU "don't GFXOFF, hold clocks" or the display "disable PSR, max refresh".
The GPU/display follow only the cap + their own per-device policies. We want one
posture that drives all three coherently, *without* a second control path fighting
the cap.

## 2. Model: two orthogonal axes that meet at one loop

The insight that makes them compose rather than conflict — they are different kinds
of thing:

- **Cap = the hard ceiling.** How much power *exists* (thermal / battery / PSU).
  Inviolable; `water_fill` divides it by priority weight.
- **Posture = how eagerly a device converts *available* headroom into performance.**
  A soft preference. *Performance* = spend all you're granted on speed (max clocks,
  no gating, max refresh). *Powersave* = leave granted budget unspent (gate,
  downclock, PSR) to save energy even when budget is available.

Orthogonal: the cap is *how much power is available*; the posture is *how willing
you are to spend it*. Performance under a tight cap still obeys the cap — it just
spends all it is *granted* on speed.

## 3. The unified control loop (one federation tick)

Today: `poll demand[i] → water_fill(cap) → grant[i] → budget_fn[i]`. The change
threads posture through the **same** loop — no second path:

```
posture P = power_policy                       # one system-wide value (§5)
for each member i:
    demand[i] = member.demand(P)               # what it wants AT posture P
grant = water_fill(cap, demand, WEIGHTS)       # cap clamps; WEIGHTS = priority only
for each member i:
    member.actuate(grant[i], P)                # seek the P-target, clamped to grant
```

Posture shapes the **demand** (input to `water_fill`) and the **actuation** (how the
grant is spent); the cap clamps. When `Σdemand ≤ cap` the posture is fully expressed
(everyone gets their target); when the cap binds, `water_fill` throttles by weight
and the posture-shaped relative demand still sets the split proportions.

### Decisions locked (review 2026-06-22)

- **D1 — posture shapes demand + actuation only; `water_fill` weights stay pure
  priority.** Posture and priority are kept orthogonal: performance posture makes
  *everyone* demand more (so the cap binds sooner and throttles fairly), but it does
  **not** re-weight who wins the split. Simpler and predictable; no conflation of
  "energy/perf tradeoff" with "who matters under contention".
- **D2 — system-wide posture only, first.** One `power_policy` drives all three.
  Per-device / per-jail override (e.g. "GPU performance, CPU powersave" for a compute
  job) is a clean later refinement once the unified path is proven (§8).

## 4. Per-device posture → levers

Each device gets a posture table (0..10), like the CPU's today. `demand(P)` reads it
to size its ask; `actuate(grant, P)` applies the levers, clamped to the grant.

| Posture | CPU *(exists)* | GPU *(driver-owned gating, `powergate.rs`)* | Display *(`display.rs` PSR/VRR)* |
|---|---|---|---|
| **0 powersave** | low ctrl/DVFS headroom, eager parking | deep+early gating (gfxoff→d3cold, short idle thresholds), low DVFS headroom | PSR after 2 idle frames, VRR floor low |
| **5 balanced** | today's defaults | gfxoff at moderate idle, mid DVFS headroom | PSR after ~N frames, mid VRR |
| **10 performance** | freq pinned max, parking blocked | shallow/no gating, clocks held high | PSR off (high idle threshold), VRR pinned high |

The GPU's **deadline-aware pre-wake stays on at every posture** — it hides gating
exit latency for free, so it is not a posture lever.

## 4.1 Calibration boundary — generic above the line, per-device below

There are two layers, and only the lower one is ever part-specific:

```
            posture 0..10  (one system value)
                  │
  ┌───────────────┴───────────────┐   GENERIC — device-independent, never calibrated
  │  posture → lever tables (§4)   │   per part: dimensionless % / patience / a gate-
  │  dimensionless aggressiveness  │   depth ordinal / a PSR frame-count.
  └───────────────┬───────────────┘
                  │ picks an operating POINT on each device's own curve
  ┌───────────────┴───────────────┐   PER-DEVICE — a small parameter set; defaults +
  │  DevicePowerProfile            │   hardware-read refinement (NOT a control rewrite).
  │  → absolute demand (mW), f*    │
  └───────────────┬───────────────┘
                  │ independent per device — no CPU×GPU matrix
        water_fill(cap, demand, WEIGHTS)   ← the ONLY place the combination is resolved
```

The control decisions (the cap split, the posture, the energy-optimal `f*`) key off
**ratios and each device's own curve**, not absolute Watts — so a *generic* power
profile gets the decisions right even when the absolute mW is only "feel". Each
device's profile is **independent** (the GPU profile never references the CPU), so
*any* CPU+GPU+display pairing composes at `water_fill` with no combination matrix.

**Generic default profiles (what ships first — we have ~90% already):**

- **CPU** — self-calibrating from the hardware: the real cpufreq table (ACPI `_PSS`,
  always readable) gives the curve and `f*` (P6-M computes it, no constants); RAPL
  where present gives real power, else a generic V²f estimate. No default to ship —
  it reads the part it boots on.
- **GPU** — a `DevicePowerProfile { peak_ops_s, vram_bw, host_bw, static_watts }`
  over the ratio-faithful roofline (`gpusim cost.rs`). The shape is universal across
  a class; only ~4 numbers move. Default = the RDNA-class profile we have; optionally
  refined by the device's advertised caps (CU count, memory width×speed → BW) or a
  tiny per-PCI-ID table. Absolute mW flagged "feel" (the shaping caveat).
- **Display** — the existing `PANEL_STATIC + scanout(pixel_clock)` + PSR model
  (`display.rs`); the only real variable (resolution×refresh = pixel clock) comes
  from the mode. Generic across panels.

Per-device calibration later is **constant-tuning behind this interface** — swap the
`DevicePowerProfile` (or sharpen the CPU power estimate), nothing in §3/§4 changes.

## 5. Plumbing

- Posture is one system value (`power_policy` sysctl, already present; its writer
  `laminar_apply_power_policy` becomes the broadcast trigger).
- Broadcast to members: extend the energy-member interface from
  `budget_fn(arg, grant)` to **`actuate_fn(arg, grant, posture)`** — the federation
  tick already iterates members, so it passes both.
  - **CPU** member: maps posture → the existing `laminar_*` knobs (fold the current
    `laminar_apply_power_policy` into the actuator so there is one path).
  - **GPU** member (kmod): the kernel writes a posture to a new
    `regSCHED_POWER_POSTURE` register alongside the existing
    `regSCHED_POWER_BUDGET_MW`; the driver maps posture → `GatePolicy`
    aggressiveness + DVFS headroom.
  - **Display** member (kmod): the kernel writes `regDISP_POSTURE`; the display maps
    posture → `PSR_IDLE_FRAMES` + VRR floor.

## 6. Coherence invariants

1. **Cap hard, posture soft.** A member never exceeds its grant regardless of
   posture; performance + tight cap → cap wins.
2. **No double-control.** Each device has exactly one controller seeking
   `min(posture_target, grant)` — posture is the set-point, grant is the ceiling.
   (Today `power_policy` sets CPU knobs *and* the cap clamps via a DVFS ceiling;
   these are unified here into the single actuator so they cannot diverge.)
3. **Posture global, weight per-entity.** Posture = the system's energy/perf
   tradeoff (one value); weight = priority under contention (per member/entity).
   Never conflated (D1).
4. **Cap = 0 (federation off) keeps posture live.** With no cap, `grant = ∞`, so
   `actuate(∞, P)` = the pure posture target — the posture still tunes all three.

## 7. How posture and cap read together (worked cases)

- **Slack (idle desktop), powersave:** demand low, cap not binding → grants ample →
  but each device *under-spends* (CPU parks, GPU gfxoff, display PSR). Min energy.
- **Slack, performance:** demand high, cap not binding → grants ample, fully spent →
  CPU pinned, GPU no-gate, display no-PSR. Max responsiveness, higher idle draw.
- **Binding cap (thermal), performance:** everyone demands max → `water_fill`
  throttles by weight → each device spends its (reduced) grant on speed; the cap is
  still honored. Posture didn't change *who* got throttled (D1), only that all asked
  for more.
- **Binding cap, powersave:** demand already modest → cap may not even bind →
  lowest power for the work.

## 8. Implementation phases (when approved)

0. **Generic default `DevicePowerProfile` (§4.1):** parameterize the GPU power model
   (`{peak_ops_s, vram_bw, host_bw, static_watts}` over the existing roofline) with
   the RDNA-class default + optional caps/PCI-ID refinement; confirm the CPU reads
   its real cpufreq table + `f*` and the display model is mode-driven. No control
   change — just the profile seam, so per-device calibration is later constant-tuning.
   **DONE** — the GPU `DeviceCost` is the profile; CPU reads its cpufreq table; the
   display model is mode-driven.
1. **Engine tier (gpusim, deterministic):** posture tables for GPU (`powergate.rs`
   gating thresholds + DVFS headroom) and display (`display.rs` PSR/VRR); unit tests
   that posture moves the operating point and the cap still clamps. **DONE** —
   `engine/src/posture.rs` (`Posture` 0..10 + generic dimensionless levers);
   `GatePolicy::for_posture` (depth cap + idle-threshold scale); `DisplayRegs`
   posture-driven PSR threshold; tests prove posture moves the point AND the
   `water_fill` cap / `power_budget_mw` still clamp at performance.
2. **Federation interface:** `actuate_fn(arg, grant, posture)`; fold the CPU
   `power_policy` application into it (invariant #2). **DONE** —
   `sys/energy_budget.h` `energy_actuate_fn(arg, mw, posture)` + posture-taking
   `energy_demand_fn`; `sched_laminar.c` threads `laminar_power_policy` through the
   federation tick (and keeps posture live when the cap is off, invariant #4); the
   CPU actuator `laminar_cpu_actuate` folds in `laminar_apply_power_policy`.
3. **Driver ABI:** `regSCHED_POWER_POSTURE` + `regDISP_POSTURE`; the kmod energy
   members map posture → their levers. **DONE** — header regs (`0x40044` / `0x3007c`);
   `amd_energy_actuate` / `amd_display_energy_actuate` write posture then budget; the
   gpusim model (`sched_regs.rs::POWER_POSTURE`, `display.rs::POSTURE`) applies them.
4. **Verify:** the four §7 cases — posture moves all three devices' operating points
   under slack; the cap clamps under pressure; `power_policy` by name drives the GPU
   gating + display PSR observably (engine tier deterministic; live tier as a
   does-it-move check, per the two-tier design). **Engine tier DONE; live in-VM
   check pending a kernel + 3-kmod rebuild.**

## 9. Deferred (not in scope of the first cut)

- **Per-device / per-jail posture override** (D2) — a foreground game jail at
  performance while the system sits at balanced; the per-jail manifest could carry a
  posture, federated under the same cap.
- **Auto-posture** (battery state, AC/DC, thermal trend) driving `power_policy`
  automatically — tracked in [power-and-sleep.md](power-and-sleep.md) (Phase 3, via `moderamend` + `ostiarius`).

## 10. Downstream consumers (note on polarity)

`0` = powersave, `5` = balanced, `10` = performance (`kern.sched.effective_power_policy`, falling back to `kern.sched.power_policy`). `atrium-tessera/kmod/tessera_fs.c` (`dc_prep_workers` derating) follows this polarity (`0–2` serial floor, `3–4` halved, `5–10` full pool).
