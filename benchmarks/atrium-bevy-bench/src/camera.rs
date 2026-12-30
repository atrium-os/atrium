//! Deterministic benchmark flythrough trajectory and optional interactive
//! WASD + mouse-look camera controls.

use std::f32::consts::TAU;

use bevy::prelude::*;

use crate::config::{BenchConfig, CameraMode};
use crate::metrics::BenchMetrics;

#[derive(Component)]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub struct BenchCamera {
    pub yaw: f32,
    pub pitch: f32,
    pub mode: CameraMode,
}

/// Pure deterministic camera pose at frame index `frame_idx`.
///
/// Sweeps both a low-elevation corridor pass (looking straight through all
/// concentric occluder rings for maximum depth complexity) and an elevated
/// architectural overlook so every A/B run measures the exact same viewpoints.
pub fn flythrough_transform(frame_idx: u32, max_radius: f32) -> Transform {
    const PERIOD_FRAMES: f32 = 360.0;
    let phase = (frame_idx as f32 / PERIOD_FRAMES) * TAU;
    let radius = (max_radius * 0.72).clamp(6.0, 42.0);

    // Oscillate smoothly between low-horizon high-overdraw corridor views (y ~= 2.2)
    // and elevated courtyard views (y ~= 9.5).
    let radial_wobble = 0.78 + 0.22 * (phase * 2.0).cos();
    let x = radius * radial_wobble * phase.cos();
    let z = radius * radial_wobble * phase.sin();
    let y = 5.2 + 3.4 * (phase * 1.5).sin();

    let look_x = 2.5 * (phase * 0.5).sin();
    let look_y = 2.4 + 1.0 * (phase * 2.0).cos();
    let look_z = 2.5 * (phase * 0.5).cos();

    Transform::from_xyz(x, y, z).looking_at(Vec3::new(look_x, look_y, look_z), Vec3::Y)
}

pub fn update_flythrough_camera(
    cfg: Res<BenchConfig>,
    metrics: Res<BenchMetrics>,
    mut q: Query<(&BenchCamera, &mut Transform)>,
) {
    let outer_radius = 6.0 + (cfg.occluder_layers as f32) * 3.4;
    for (cam, mut tf) in &mut q {
        if cam.mode == CameraMode::Flythrough {
            *tf = flythrough_transform(metrics.total_frames, outer_radius);
        }
    }
}

#[cfg(feature = "desktop")]
pub fn update_interactive_camera(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    mouse_motion: Res<bevy::input::mouse::AccumulatedMouseMotion>,
    cfg: Res<BenchConfig>,
    stats: Res<crate::scene::SceneStats>,
    mut metrics: ResMut<BenchMetrics>,
    mut exit: MessageWriter<bevy::app::AppExit>,
    mut q: Query<(&mut BenchCamera, &mut Transform)>,
) {
    if keys.just_pressed(KeyCode::Escape) {
        if crate::metrics::emit_report(&cfg, &stats, &mut metrics).is_err() {
            exit.write(bevy::app::AppExit::from_code(1));
        } else {
            exit.write(bevy::app::AppExit::Success);
        }
        return;
    }

    for (mut cam, mut tf) in &mut q {
        if keys.just_pressed(KeyCode::Space) {
            cam.mode = match cam.mode {
                CameraMode::Flythrough => {
                    let (yaw, pitch, _) = tf.rotation.to_euler(EulerRot::YXZ);
                    cam.yaw = yaw;
                    cam.pitch = pitch;
                    CameraMode::Interactive
                }
                CameraMode::Interactive => CameraMode::Flythrough,
            };
        }
        if cam.mode != CameraMode::Interactive {
            continue;
        }

        if mouse_buttons.pressed(MouseButton::Right) {
            let delta = mouse_motion.delta;
            cam.yaw -= delta.x * 0.003;
            cam.pitch = (cam.pitch - delta.y * 0.003).clamp(-1.45, 1.45);
            tf.rotation = Quat::from_euler(EulerRot::YXZ, cam.yaw, cam.pitch, 0.0);
        }

        let mut dir = Vec3::ZERO;
        let forward = tf.forward().as_vec3();
        let right = tf.right().as_vec3();
        if keys.pressed(KeyCode::KeyW) {
            dir += forward;
        }
        if keys.pressed(KeyCode::KeyS) {
            dir -= forward;
        }
        if keys.pressed(KeyCode::KeyD) {
            dir += right;
        }
        if keys.pressed(KeyCode::KeyA) {
            dir -= right;
        }
        if keys.pressed(KeyCode::KeyE) {
            dir += Vec3::Y;
        }
        if keys.pressed(KeyCode::KeyQ) {
            dir -= Vec3::Y;
        }
        if dir.length_squared() > 1e-6 {
            let speed = if keys.pressed(KeyCode::ShiftLeft) || keys.pressed(KeyCode::ShiftRight) {
                24.0
            } else {
                8.0
            };
            tf.translation += dir.normalize() * speed * time.delta_secs();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flythrough_trajectory_is_deterministic_and_periodic() {
        let a = flythrough_transform(42, 24.0);
        let b = flythrough_transform(42, 24.0);
        assert_eq!(a.translation, b.translation);
        assert_eq!(a.rotation, b.rotation);

        let c = flythrough_transform(0, 24.0);
        let d = flythrough_transform(180, 24.0);
        assert!((c.translation - d.translation).length() > 5.0);
    }
}
