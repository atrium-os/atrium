//! Two-speed System Quality Control & Dynamic Resolution Scaling (DRS)
//! (`docs/design/native-graphics-compute-stack.md` §5).
//!
//! Apps target a frame budget and quality bias provided by Curia / `gpu-brokerd`
//! rather than exposing dozens of brittle manual graphics sliders:
//! - **Fast inner loop (per-frame DRS):** drops internal render resolution
//!   immediately when GPU frame time exceeds 90% of budget (or when thermal
//!   headroom tightens), holds inside a `[78%, 90%]` deadband to eliminate
//!   oscillation, and recovers slowly only after `N` consecutive frames under
//!   78% of budget.
//! - **Slow outer loop (multi-frame):** adjusts scene-level `shadow_scale` and
//!   `lod_bias` only under sustained overload or thermal throttling.
//! - **`QualityBias::Fixed`:** locks DRS to `1.0` (100% native resolution, zero
//!   LOD/shadow changes) for CAD, creative apps, and bit-exact golden tests.

/// User-facing smoothness preference from Curia (`gpu-policy.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetSmoothness {
    /// Follow the display's native / VRR refresh rate.
    MatchDisplay,
    /// Target 60 FPS (`16_667 us`).
    Fps60,
    /// Target 120 FPS (`8_333 us`).
    Fps120,
    /// Target 30 FPS (`33_333 us`) to conserve battery and thermals.
    Battery,
}

impl TargetSmoothness {
    /// Convert this preference into a concrete per-frame budget in microseconds.
    pub fn target_frame_us(self, display_refresh_hz: u32) -> u32 {
        match self {
            Self::MatchDisplay => 1_000_000 / display_refresh_hz.clamp(24, 480),
            Self::Fps60 => 16_667,
            Self::Fps120 => 8_333,
            Self::Battery => 33_333,
        }
    }
}

/// User-facing quality bias from Curia / `gpu-brokerd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QualityBias {
    /// Prefer sharper resolution (`85%..=100%` DRS).
    Fidelity,
    /// Default balanced curve (`70%..=100%` DRS).
    Balanced,
    /// Prioritize consistent frame pacing (`65%..=100%` DRS).
    Responsive,
    /// Locked `100%` native rendering (CAD, creative tools, golden tests).
    Fixed,
}

/// Coarse GPU thermal headroom tier reported by ABI v3 `QUERY_TELEMETRY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ThermalTier {
    Nominal,
    Warm,
    Throttling,
    Critical,
}

/// Combined frame budget and thermal state delivered by `Device::target_budget()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetBudget {
    /// Target frame time in microseconds (`0` = match display refresh).
    pub target_frame_us: u32,
    pub quality_bias: QualityBias,
    pub thermal_tier: ThermalTier,
}

impl Default for TargetBudget {
    fn default() -> Self {
        Self {
            target_frame_us: 0,
            quality_bias: QualityBias::Fixed,
            thermal_tier: ThermalTier::Nominal,
        }
    }
}

/// Output of one [`QualityController`] step applied before submitting the next frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QualityDecision {
    /// Internal scene render width (`1..=surface_width`, even when scaled).
    pub render_width: u32,
    /// Internal scene render height (`1..=surface_height`, even when scaled).
    pub render_height: u32,
    /// Active linear DRS scale factor (`0.65..=1.0`).
    pub drs_scale: f32,
    /// Slow-loop shadow resolution multiplier (`0.5..=1.0`).
    pub shadow_scale: f32,
    /// Slow-loop texture/geometry LOD bias (`0.0..=1.0`).
    pub lod_bias: f32,
}

#[derive(Debug, Clone, Copy)]
struct BiasProfile {
    min_scale: f32,
    down_step: f32,
    up_step: f32,
    up_hold_frames: u32,
}

fn profile_for(bias: QualityBias) -> BiasProfile {
    match bias {
        QualityBias::Fidelity => BiasProfile {
            min_scale: 0.85,
            down_step: 0.04,
            up_step: 0.02,
            up_hold_frames: 12,
        },
        QualityBias::Balanced => BiasProfile {
            min_scale: 0.70,
            down_step: 0.06,
            up_step: 0.02,
            up_hold_frames: 10,
        },
        QualityBias::Responsive => BiasProfile {
            min_scale: 0.65,
            down_step: 0.08,
            up_step: 0.02,
            up_hold_frames: 8,
        },
        QualityBias::Fixed => BiasProfile {
            min_scale: 1.00,
            down_step: 0.0,
            up_step: 0.0,
            up_hold_frames: u32::MAX,
        },
    }
}

fn thermal_scale_cap(tier: ThermalTier) -> f32 {
    match tier {
        ThermalTier::Nominal => 1.00,
        ThermalTier::Warm => 0.95,
        ThermalTier::Throttling => 0.80,
        ThermalTier::Critical => 0.65,
    }
}

fn quantize_dim(full: u32, scale: f32) -> u32 {
    if full <= 1 {
        return full.max(1);
    }
    if scale >= 0.995 || full <= 2 {
        return full;
    }
    let raw = ((full as f32) * scale).round() as u32;
    // Align down to even pixel dimensions so 2x2 pixel quads never straddle odd edges.
    let even = (raw & !1).max(2);
    even.min(full)
}

/// Two-speed closed-loop quality controller driving zero-allocation DRS.
#[derive(Debug, Clone)]
pub struct QualityController {
    surface_extent: (u32, u32),
    display_refresh_hz: u32,
    budget: TargetBudget,
    current_scale: f32,
    ema_frame_us: f32,
    has_sample: bool,
    below_budget_streak: u32,
    over_budget_streak: u32,
    shadow_scale: f32,
    lod_bias: f32,
}

impl QualityController {
    /// Construct a controller for a pre-allocated surface of `surface_extent`.
    /// Defaults to `QualityBias::Fixed` (`100%` native scale) until a budget is applied.
    pub fn new(surface_extent: (u32, u32)) -> Self {
        Self {
            surface_extent: (surface_extent.0.max(1), surface_extent.1.max(1)),
            display_refresh_hz: 60,
            budget: TargetBudget::default(),
            current_scale: 1.0,
            ema_frame_us: 0.0,
            has_sample: false,
            below_budget_streak: 0,
            over_budget_streak: 0,
            shadow_scale: 1.0,
            lod_bias: 0.0,
        }
    }

    /// Update the display refresh rate used when `target_frame_us == 0` (`MatchDisplay`).
    pub fn set_display_refresh_hz(&mut self, hz: u32) {
        self.display_refresh_hz = hz.clamp(24, 480);
    }

    /// Update the active [`TargetBudget`] from Curia / `gpu-brokerd` / executor telemetry.
    pub fn set_target_budget(&mut self, budget: TargetBudget) {
        self.budget = budget;
        if budget.quality_bias == QualityBias::Fixed {
            self.current_scale = 1.0;
            self.below_budget_streak = 0;
            self.over_budget_streak = 0;
            self.shadow_scale = 1.0;
            self.lod_bias = 0.0;
        } else {
            let cap = thermal_scale_cap(budget.thermal_tier);
            let min_s = profile_for(budget.quality_bias).min_scale.min(cap);
            self.current_scale = self.current_scale.clamp(min_s, cap);
            self.apply_thermal_outer_loop();
        }
    }

    /// Active [`TargetBudget`].
    pub fn target_budget(&self) -> TargetBudget {
        self.budget
    }

    /// Effective per-frame target in microseconds (clamped to `<= 1_000_000`).
    pub fn effective_target_us(&self) -> u32 {
        if self.budget.target_frame_us > 0 {
            self.budget.target_frame_us.min(1_000_000)
        } else {
            TargetSmoothness::MatchDisplay.target_frame_us(self.display_refresh_hz)
        }
    }

    /// Snapshot the current [`QualityDecision`] without advancing frame history.
    pub fn current_decision(&self) -> QualityDecision {
        if self.budget.quality_bias == QualityBias::Fixed {
            return QualityDecision {
                render_width: self.surface_extent.0,
                render_height: self.surface_extent.1,
                drs_scale: 1.0,
                shadow_scale: 1.0,
                lod_bias: 0.0,
            };
        }
        QualityDecision {
            render_width: quantize_dim(self.surface_extent.0, self.current_scale),
            render_height: quantize_dim(self.surface_extent.1, self.current_scale),
            drs_scale: self.current_scale,
            shadow_scale: self.shadow_scale,
            lod_bias: self.lod_bias,
        }
    }

    /// Feed the most recent GPU/scene frame time in microseconds and compute the
    /// next frame's [`QualityDecision`].
    pub fn observe_frame(&mut self, frame_us: u64) -> QualityDecision {
        if self.budget.quality_bias == QualityBias::Fixed {
            return self.current_decision();
        }

        let target = self.effective_target_us().max(1) as f32;
        let sample = (frame_us as f32).min(target * 4.0);
        if !self.has_sample {
            self.ema_frame_us = sample;
            self.has_sample = true;
        } else {
            let alpha = if sample > self.ema_frame_us {
                0.45
            } else {
                0.20
            };
            self.ema_frame_us += alpha * (sample - self.ema_frame_us);
        }

        let profile = profile_for(self.budget.quality_bias);
        let max_scale = thermal_scale_cap(self.budget.thermal_tier);
        let min_scale = profile.min_scale.min(max_scale);

        let high_water = target * 0.90;
        let low_water = target * 0.78;
        let ema_low_water = target * 0.80;

        if sample > high_water || self.ema_frame_us > high_water {
            self.below_budget_streak = 0;
            self.over_budget_streak = self.over_budget_streak.saturating_add(1);
            let overshoot = ((sample / (target * 0.88)) - 1.0).clamp(0.0, 0.25);
            let drop = profile.down_step.max(overshoot * 0.5);
            self.current_scale = (self.current_scale - drop).clamp(min_scale, max_scale);
        } else if sample < low_water && self.ema_frame_us < ema_low_water {
            self.over_budget_streak = 0;
            self.below_budget_streak = self.below_budget_streak.saturating_add(1);
            if self.below_budget_streak >= profile.up_hold_frames {
                self.current_scale =
                    (self.current_scale + profile.up_step).clamp(min_scale, max_scale);
                self.below_budget_streak = 0;
            } else {
                self.current_scale = self.current_scale.clamp(min_scale, max_scale);
            }
        } else {
            // Inside [78%, 90%] deadband: hold steady to prevent resolution thrashing.
            self.over_budget_streak = 0;
            self.below_budget_streak = 0;
            self.current_scale = self.current_scale.clamp(min_scale, max_scale);
        }

        self.apply_thermal_outer_loop();
        self.current_decision()
    }

    fn apply_thermal_outer_loop(&mut self) {
        if self.budget.quality_bias == QualityBias::Fixed {
            self.shadow_scale = 1.0;
            self.lod_bias = 0.0;
            return;
        }
        let cool_enough = !self.has_sample
            || self.ema_frame_us < (self.effective_target_us() as f32) * 0.75;
        let max_scale = thermal_scale_cap(self.budget.thermal_tier);
        match self.budget.thermal_tier {
            ThermalTier::Critical => {
                self.shadow_scale = 0.50;
                self.lod_bias = 1.0;
            }
            ThermalTier::Throttling => {
                self.shadow_scale = 0.75;
                self.lod_bias = 0.5;
            }
            ThermalTier::Warm | ThermalTier::Nominal => {
                if self.over_budget_streak >= 8 {
                    self.shadow_scale = 0.75;
                    self.lod_bias = 0.5;
                } else {
                    // Immediately lift the Critical floor once out of Critical/Throttling.
                    if self.shadow_scale < 0.75 {
                        self.shadow_scale = 0.75;
                    }
                    if self.lod_bias > 0.5 {
                        self.lod_bias = 0.5;
                    }
                    if self.current_scale >= max_scale - 0.02
                        && self.over_budget_streak == 0
                        && cool_enough
                    {
                        self.shadow_scale = 1.0;
                        self.lod_bias = 0.0;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_bias_locks_to_native_resolution_even_under_spike_and_critical_thermal() {
        let mut qc = QualityController::new((1920, 1080));
        qc.set_target_budget(TargetBudget {
            target_frame_us: 8_333,
            quality_bias: QualityBias::Fixed,
            thermal_tier: ThermalTier::Critical,
        });
        for _ in 0..30 {
            let d = qc.observe_frame(50_000);
            assert_eq!(d.render_width, 1920);
            assert_eq!(d.render_height, 1080);
            assert_eq!(d.drs_scale, 1.0);
            assert_eq!(d.shadow_scale, 1.0);
            assert_eq!(d.lod_bias, 0.0);
        }
    }

    #[test]
    fn asymmetric_hysteresis_drops_fast_holds_deadband_and_recovers_slowly() {
        let mut qc = QualityController::new((1920, 1080));
        qc.set_target_budget(TargetBudget {
            target_frame_us: 16_667, // 60 FPS
            quality_bias: QualityBias::Balanced,
            thermal_tier: ThermalTier::Nominal,
        });

        // Single heavy spike (> 90% of 16_667 = 15_000 us) drops immediately.
        let d1 = qc.observe_frame(22_000);
        assert!(d1.drs_scale < 0.95, "expected immediate drop, got {}", d1.drs_scale);
        assert!(d1.render_width < 1920 && d1.render_width % 2 == 0);
        assert!(d1.render_height < 1080 && d1.render_height % 2 == 0);

        // Sustained pressure reaches Balanced floor (0.70) without dipping below.
        let mut d_floor = d1;
        for _ in 0..12 {
            d_floor = qc.observe_frame(25_000);
        }
        assert!(
            (d_floor.drs_scale - 0.70).abs() < 1e-5,
            "expected Balanced floor 0.70, got {}",
            d_floor.drs_scale
        );
        assert_eq!(d_floor.shadow_scale, 0.75, "sustained overload engages slow loop");
        assert_eq!(d_floor.lod_bias, 0.5);

        // Frames inside [78%, 90%] deadband (~14_000 us) must NOT oscillate.
        // First cool EMA into deadband.
        for _ in 0..10 {
            let _ = qc.observe_frame(14_000);
        }
        let steady = qc.current_decision().drs_scale;
        for _ in 0..20 {
            let d = qc.observe_frame(14_000);
            assert_eq!(d.drs_scale, steady, "deadband must hold scale steady");
        }

        // Light load (< 78% of budget = 13_000 us) climbs back gradually to 1.00.
        let mut prev = steady;
        for _ in 0..200 {
            let d = qc.observe_frame(7_000);
            assert!(d.drs_scale >= prev - 1e-6, "recovery must be monotonic");
            prev = d.drs_scale;
        }
        let final_d = qc.current_decision();
        assert_eq!(final_d.render_width, 1920);
        assert_eq!(final_d.render_height, 1080);
        assert_eq!(final_d.drs_scale, 1.0);
        assert_eq!(final_d.shadow_scale, 1.0);
        assert_eq!(final_d.lod_bias, 0.0);
    }

    #[test]
    fn thermal_tier_caps_drs_and_outer_loop_even_under_light_load() {
        let mut qc = QualityController::new((1280, 720));
        qc.set_target_budget(TargetBudget {
            target_frame_us: 16_667,
            quality_bias: QualityBias::Fidelity,
            thermal_tier: ThermalTier::Throttling,
        });
        let d = qc.observe_frame(4_000);
        assert!(d.drs_scale <= 0.80 + 1e-6);
        assert_eq!(d.shadow_scale, 0.75);
        assert_eq!(d.lod_bias, 0.5);

        qc.set_target_budget(TargetBudget {
            target_frame_us: 16_667,
            quality_bias: QualityBias::Fidelity,
            thermal_tier: ThermalTier::Critical,
        });
        let d2 = qc.observe_frame(4_000);
        assert!(d2.drs_scale <= 0.65 + 1e-6);
        assert_eq!(d2.shadow_scale, 0.50);
        assert_eq!(d2.lod_bias, 1.0);
    }

    #[test]
    fn thermal_cooling_critical_to_warm_to_nominal_recovers_outer_loop() {
        let mut qc = QualityController::new((1920, 1080));
        qc.set_target_budget(TargetBudget {
            target_frame_us: 16_667,
            quality_bias: QualityBias::Balanced,
            thermal_tier: ThermalTier::Critical,
        });
        let crit = qc.observe_frame(4_000);
        assert_eq!(crit.shadow_scale, 0.50);
        assert_eq!(crit.lod_bias, 1.0);

        // Cool from Critical -> Warm: Critical floor lifts immediately (0.50 -> 0.75),
        // and under light load recovers fully to (1.0, 0.0) while still Warm.
        qc.set_target_budget(TargetBudget {
            target_frame_us: 16_667,
            quality_bias: QualityBias::Balanced,
            thermal_tier: ThermalTier::Warm,
        });
        let immediate_warm = qc.current_decision();
        assert!(immediate_warm.shadow_scale >= 0.75);
        assert!(immediate_warm.lod_bias <= 0.5);

        for _ in 0..200 {
            let _ = qc.observe_frame(4_000);
        }
        let warm_recovered = qc.current_decision();
        assert!((warm_recovered.drs_scale - 0.95).abs() < 1e-5);
        assert_eq!(warm_recovered.shadow_scale, 1.0);
        assert_eq!(warm_recovered.lod_bias, 0.0);

        // Sustained overload while Warm engages slow loop, then recovers once light load returns.
        for _ in 0..12 {
            let _ = qc.observe_frame(24_000);
        }
        assert_eq!(qc.current_decision().shadow_scale, 0.75);
        for _ in 0..200 {
            let _ = qc.observe_frame(4_000);
        }
        assert_eq!(qc.current_decision().shadow_scale, 1.0);
        assert_eq!(qc.current_decision().lod_bias, 0.0);

        // Cool from Warm -> Nominal reaches full 1.00.
        qc.set_target_budget(TargetBudget {
            target_frame_us: 16_667,
            quality_bias: QualityBias::Balanced,
            thermal_tier: ThermalTier::Nominal,
        });
        for _ in 0..60 {
            let _ = qc.observe_frame(4_000);
        }
        assert_eq!(qc.current_decision().drs_scale, 1.0);
        assert_eq!(qc.current_decision().shadow_scale, 1.0);
        assert_eq!(qc.current_decision().lod_bias, 0.0);
    }

    #[test]
    fn small_and_odd_surface_extents_stay_in_bounds() {
        for (w, h) in [(1, 1), (2, 2), (3, 5), (64, 48), (1366, 768)] {
            let mut qc = QualityController::new((w, h));
            qc.set_target_budget(TargetBudget {
                target_frame_us: 8_333,
                quality_bias: QualityBias::Responsive,
                thermal_tier: ThermalTier::Critical,
            });
            let d = qc.observe_frame(30_000);
            assert!(d.render_width >= 1 && d.render_width <= w);
            assert!(d.render_height >= 1 && d.render_height <= h);
        }
    }

    #[test]
    fn high_refresh_display_match_budget_triggers_drs_downscale() {
        let mut qc = QualityController::new((1920, 1080));
        qc.set_display_refresh_hz(120);
        qc.set_target_budget(TargetBudget {
            target_frame_us: 0, // MatchDisplay
            quality_bias: QualityBias::Balanced,
            thermal_tier: ThermalTier::Nominal,
        });
        assert_eq!(qc.effective_target_us(), 8_333);
        // 9.5 ms exceeds 90% of the 120 Hz budget (7.5 ms) even though it is well
        // below a 60 Hz budget, so DRS must downscale immediately.
        let d = qc.observe_frame(9_500);
        assert!(d.drs_scale < 1.0, "expected downscale at 120 Hz, got {:?}", d);
        assert!(d.render_width < 1920 && d.render_height < 1080);
    }
}
