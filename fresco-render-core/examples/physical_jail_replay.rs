//! Replay committed jail-gate snapshots on a Vulkan GPU and compare each
//! linear channel with the independent reference emitted by the guest verifier.
use std::error::Error;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fresco_render_core::physical::{
    DiffuseMaterial, EnvironmentLight, PhysicalScene, PinholeCamera, Surface,
};
use fresco_vulkan::HeadlessRenderer;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const WIDTH: u32 = 80;
const HEIGHT: u32 = 60;
const PIXELS: usize = WIDTH as usize * HEIGHT as usize;

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(format!("oversized gate artifact {}", path.display()).into());
    }
    Ok(data)
}

fn replay(owner: &str, snapshots: &Path, reference: &Path, output: &Path) -> Result<()> {
    let mut gpu = HeadlessRenderer::new(WIDTH, HEIGHT)?;
    let mut previous = Vec::new();
    println!("owner={owner} device={}", gpu.physical_device_name());
    for version in 1..=2 {
        let bytes = read_bounded(
            &snapshots.join(format!("scene-{version}.postcard")),
            fresco_3d::MAX_SNAPSHOT_BYTES,
        )?;
        let snapshot = fresco_3d::decode_snapshot(&bytes)?;
        let camera = snapshot.camera;
        let scene = PhysicalScene {
            surfaces: snapshot
                .surfaces
                .into_iter()
                .map(|(mesh, surface)| Surface {
                    mesh,
                    material: DiffuseMaterial {
                        reflectance: surface.reflectance,
                    },
                })
                .collect(),
            camera: PinholeCamera {
                origin: camera.origin,
                lower_left: camera.lower_left,
                horizontal: camera.horizontal,
                vertical: camera.vertical,
            },
            light: EnvironmentLight {
                radiance: snapshot.environment.radiance,
            },
        };
        let before = gpu.physical_triangle_upload_bytes();
        let pixels = scene.render(&mut gpu, 64, 2)?;
        let uploaded = gpu.physical_triangle_upload_bytes() - before;
        let name = format!("{owner}-{version}");
        let oracle = read_bounded(
            &reference.join(format!("{name}.cpu.rgba64f-le")),
            PIXELS * 32,
        )?;
        if oracle.len() != PIXELS * 32 || pixels.len() != PIXELS {
            return Err(format!("{name}: incomplete frame").into());
        }
        let mut sum = 0.0;
        let mut worst = 0.0_f64;
        let mut raw = Vec::with_capacity(PIXELS * 16);
        for (pixel, cpu) in pixels.iter().zip(oracle.chunks_exact(32)) {
            for (i, (value, want)) in pixel.iter().zip(cpu.chunks_exact(8)).enumerate() {
                let want = f64::from_le_bytes(want.try_into()?);
                if !value.is_finite()
                    || !want.is_finite()
                    || (i == 3 && (*value != 1.0 || want != 1.0))
                {
                    return Err(format!("{name}: invalid radiance or opacity").into());
                }
                raw.extend_from_slice(&value.to_le_bytes());
                let difference = (f64::from(*value) - want).abs();
                worst = worst.max(difference);
                sum += difference * difference;
            }
        }
        let rmse = (sum / (PIXELS * 3) as f64).sqrt();
        File::create(output.join(format!("{name}.gpu.rgba32f-le")))?.write_all(&raw)?;
        println!("{name} pixels={PIXELS} max_abs={worst:.9} rgb_rmse={rmse:.9} triangle_upload_bytes={uploaded}");
        if worst > 0.016 || rmse > 0.001 || (version == 1) != (uploaded > 0) {
            return Err(format!("{name}: image or retained geometry gate failed").into());
        }
        if version == 2 && (previous == raw) != (owner == "b") {
            return Err(format!("{name}: unexpected result of camera update").into());
        }
        previous = raw;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [a, b, reference, output] = args.as_slice() else {
        return Err(
            "usage: physical_jail_replay WORKER_A WORKER_B VERIFIED_REFERENCES OUTPUT".into(),
        );
    };
    fs::create_dir_all(output)?;
    replay("a", a, reference, output)?;
    replay("b", b, reference, output)
}
