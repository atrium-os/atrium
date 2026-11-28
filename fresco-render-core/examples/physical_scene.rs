//! Compare GPU diffuse transport with an independent f64 plane/edge tracer.
//! Run with a single argument naming the output directory.
#[path = "physical_scene/reference.rs"]
mod reference;

use fresco_protocol::mesh::MeshParams;
use fresco_render_core::physical::{
    DiffuseMaterial, EnvironmentLight, PhysicalScene, PinholeCamera, Surface,
};
use fresco_vulkan::HeadlessRenderer;
use reference::{add, cross, scale, sub, unit, Frame, Vec3, SAMPLES};
use std::{
    error::Error,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

const WIDTH: u32 = 80;
const HEIGHT: u32 = 60;
const MAX_ERROR: f64 = 0.016;
const MAX_RMSE: f64 = 0.001;
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

fn camera(origin: Vec3, target: Vec3) -> PinholeCamera {
    let forward = unit(sub(target, origin));
    let right = unit(cross(forward, [0., 1., 0.]));
    let up = cross(right, forward);
    let height = 2. * (42_f64.to_radians() / 2.).tan();
    let vertical = scale(up, height);
    let horizontal = scale(right, height * f64::from(WIDTH) / f64::from(HEIGHT));
    let lower_left = sub(add(origin, forward), scale(add(horizontal, vertical), 0.5));
    PinholeCamera {
        origin: origin.map(|x| x as f32),
        lower_left: lower_left.map(|x| x as f32),
        horizontal: horizontal.map(|x| x as f32),
        vertical: vertical.map(|x| x as f32),
    }
}

fn quad(positions: [[f32; 3]; 4], reflectance: [f32; 3]) -> Surface {
    Surface {
        mesh: MeshParams {
            positions: positions.to_vec(),
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        },
        material: DiffuseMaterial { reflectance },
    }
}

fn fixture() -> PhysicalScene {
    PhysicalScene {
        surfaces: vec![
            quad(
                [
                    [-2.1, 0., -1.93],
                    [-2.1, 0., 2.07],
                    [2.1, 0., 2.07],
                    [2.1, 0., -1.93],
                ],
                [0.64, 0.67, 0.71],
            ),
            quad(
                [
                    [-0.84, 0., -0.76],
                    [0.84, 0., -0.76],
                    [0.84, 1.41, -0.76],
                    [-0.84, 1.41, -0.76],
                ],
                [0.84, 0.12, 0.045],
            ),
        ],
        camera: camera([2.3, 1.8, 3.6], [0., 0.55, -0.15]),
        light: EnvironmentLight {
            radiance: [0.9, 0.95, 1.],
        },
    }
}

fn write_ppm(path: &Path, rgb: impl Iterator<Item = Vec3>) -> Result<()> {
    let mut bytes = format!("P6\n{WIDTH} {HEIGHT}\n255\n").into_bytes();
    for pixel in rgb {
        for linear in pixel {
            let value = linear.clamp(0., 1.);
            let srgb = if value <= 0.0031308 {
                12.92 * value
            } else {
                1.055 * value.powf(1. / 2.4) - 0.055
            };
            bytes.push((srgb * 255.).round() as u8);
        }
    }
    fs::write(path, bytes)?;
    Ok(())
}

struct Case {
    gpu: Vec<[f32; 4]>,
    cpu: Frame,
}

fn render_case(
    name: &str,
    scene: &PhysicalScene,
    bounces: u32,
    gpu: &mut HeadlessRenderer,
    output: &Path,
    report: &mut String,
) -> Result<Case> {
    let cpu = reference::render(scene, WIDTH, HEIGHT, bounces);
    let pixels = scene.render(gpu, SAMPLES, bounces)?;
    if pixels.len() != cpu.rgb.len() {
        return Err(format!(
            "{name} read {} pixels, expected {}",
            pixels.len(),
            cpu.rgb.len()
        )
        .into());
    }
    let dir = output.join(name);
    fs::create_dir_all(&dir)?;
    let mut gpu_file = std::io::BufWriter::new(fs::File::create(dir.join("gpu.rgba32f-le"))?);
    let mut cpu_file = std::io::BufWriter::new(fs::File::create(dir.join("cpu.rgba64f-le"))?);
    let mut worst = (0.0, 0, 0);
    let mut sum_squared = 0.;
    for (i, (got, want)) in pixels.iter().zip(&cpu.rgb).enumerate() {
        if got[3] != 1. || !got.iter().all(|x| x.is_finite()) || !want.iter().all(|x| x.is_finite())
        {
            return Err(format!(
                "{name} invalid radiance or alpha at pixel {i}: {got:?}, {want:?}"
            )
            .into());
        }
        for value in got {
            gpu_file.write_all(&value.to_le_bytes())?;
        }
        for value in [want[0], want[1], want[2], 1.] {
            cpu_file.write_all(&value.to_le_bytes())?;
        }
        for ch in 0..3 {
            let e = (f64::from(got[ch]) - want[ch]).abs();
            sum_squared += e * e;
            if e > worst.0 {
                worst = (e, i, ch);
            }
        }
    }
    gpu_file.flush()?;
    cpu_file.flush()?;
    write_ppm(
        &dir.join("gpu.ppm"),
        pixels
            .iter()
            .map(|p| [p[0].into(), p[1].into(), p[2].into()]),
    )?;
    write_ppm(&dir.join("cpu.ppm"), cpu.rgb.iter().copied())?;
    let rmse = (sum_squared / (3 * pixels.len()) as f64).sqrt();
    let (e, index, channel) = worst;
    writeln!(report, "{name}: bounces={bounces} pixels={} max_abs={e:.9} rmse={rmse:.9} worst_at=({},{},{channel})", pixels.len(), index % WIDTH as usize, index / WIDTH as usize)?;
    if e > MAX_ERROR || rmse > MAX_RMSE {
        return Err(format!(
            "{name} exceeded tolerance: max_abs={e} rmse={rmse}, GPU {:?}, CPU {:?}",
            pixels[index], cpu.rgb[index]
        )
        .into());
    }
    Ok(Case { gpu: pixels, cpu })
}

fn positive_controls(
    base: &Case,
    single: &Case,
    dark: &Case,
    green: &Case,
    moved: &Case,
    scene: &PhysicalScene,
    report: &mut String,
) -> Result<()> {
    if dark.gpu.iter().any(|p| p[..3] != [0.; 3]) {
        return Err("light-off scene emitted nonzero radiance".into());
    }
    let mut background = 0;
    let mut camera_changes = 0;
    let mut floor_bleed = 0;
    let mut witness: Option<(u32, usize, Vec3, Vec3)> = None;
    for i in 0..base.gpu.len() {
        let surface = base.cpu.primary_surface[i];
        let camera_surface = moved.cpu.primary_surface[i];
        if surface.is_none() && camera_surface.is_none() {
            for sample in [&base.gpu[i], &single.gpu[i], &green.gpu[i], &moved.gpu[i]] {
                if (0..3).any(|k| (sample[k] - scene.light.radiance[k]).abs() > 0.00001) {
                    return Err("background changed under a camera, material or bounce edit".into());
                }
            }
            background += 1;
        }
        if surface != camera_surface
            && (0..3).any(|k| (green.gpu[i][k] - moved.gpu[i][k]).abs() > 0.05)
        {
            camera_changes += 1;
        }
        let paths = base.cpu.lit_floor_panel_paths[i];
        if paths == 0 {
            continue;
        }
        let recovered: Vec3 =
            std::array::from_fn(|k| f64::from(base.gpu[i][k]) - f64::from(single.gpu[i][k]));
        let predicted: Vec3 = std::array::from_fn(|k| {
            f64::from(paths) / f64::from(SAMPLES)
                * f64::from(scene.surfaces[0].material.reflectance[k])
                * f64::from(scene.surfaces[1].material.reflectance[k])
                * f64::from(scene.light.radiance[k])
        });
        if (0..3).any(|k| (recovered[k] - predicted[k]).abs() > 2. * MAX_ERROR) {
            return Err(format!("floor indirect radiance disagrees with its {paths} independently counted floor/panel/environment paths at {i}").into());
        }
        let edited = green.gpu[i];
        if recovered[0] > 0.03
            && recovered[0] > 3. * recovered[1]
            && edited[0] < base.gpu[i][0] - 0.02
            && edited[1] > base.gpu[i][1] + 0.02
        {
            floor_bleed += 1;
            if witness.as_ref().is_none_or(|(n, ..)| paths > *n) {
                witness = Some((paths, i, recovered, predicted));
            }
        }
    }
    let Some((paths, i, got, want)) = witness else {
        return Err("no floor pixel showed the expected second-bounce colour transfer".into());
    };
    writeln!(report, "stable_background_pixels={background} camera_silhouette_changes={camera_changes} floor_pixels_showing_indirect_colour_edit={floor_bleed}")?;
    writeln!(report, "floor_witness=({},{}) primary=floor secondary=panel environment_paths={paths}/{SAMPLES} two_minus_one_gpu={got:.6?} predicted={want:.6?}", i % WIDTH as usize,i / WIDTH as usize)?;
    if background < 10 || camera_changes < 10 || floor_bleed < 10 {
        return Err("too few pixels passed the positive controls".into());
    }
    Ok(())
}

fn run(output: &Path, report: &mut String) -> Result<()> {
    let scene = fixture();
    let mut gpu = HeadlessRenderer::new(WIDTH, HEIGHT)?;
    writeln!(report, "device={} dimensions={WIDTH}x{HEIGHT} samples={SAMPLES} max_abs_limit={MAX_ERROR} rmse_limit={MAX_RMSE}", gpu.physical_device_name())?;
    // Every consecutive frame changes exactly one control.
    let single = render_case("one-bounce", &scene, 1, &mut gpu, output, report)?;
    let initial = gpu.physical_triangle_upload_bytes();
    let base = render_case("two-bounce", &scene, 2, &mut gpu, output, report)?;
    let after_depth = gpu.physical_triangle_upload_bytes();
    let mut variant = scene.clone();
    variant.surfaces[1].material.reflectance = [0.05, 0.74, 0.16];
    let green = render_case("green-panel", &variant, 2, &mut gpu, output, report)?;
    let after_material = gpu.physical_triangle_upload_bytes();
    variant.camera = camera([-1.78, 1.54, 3.49], [0.15, 0.55, -0.18]);
    let moved = render_case("camera-moved", &variant, 2, &mut gpu, output, report)?;
    let after_camera = gpu.physical_triangle_upload_bytes();
    variant.light.radiance = [0.; 3];
    let dark = render_case("light-off", &variant, 2, &mut gpu, output, report)?;
    let after_light = gpu.physical_triangle_upload_bytes();
    writeln!(report,"cumulative_gpu_triangle_upload_bytes: initial={initial} depth={after_depth} material={after_material} camera={after_camera} light={after_light}")?;
    if initial == 0
        || after_depth != initial
        || after_material != after_depth + 32
        || [after_camera, after_light] != [after_material; 2]
    {
        return Err(
            "expected one initial triangle upload, then only two 16-byte panel albedo updates"
                .into(),
        );
    }
    positive_controls(&base, &single, &dark, &green, &moved, &scene, report)
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(
        args.next()
            .ok_or("usage: physical_scene OUTPUT_DIRECTORY")?,
    );
    if args.next().is_some() {
        return Err("usage: physical_scene OUTPUT_DIRECTORY".into());
    }
    fs::create_dir_all(&output)?;
    let mut report = String::new();
    let result = run(&output, &mut report);
    match &result {
        Ok(()) => writeln!(report, "PASS")?,
        Err(error) => writeln!(report, "FAIL {error}")?,
    }
    fs::write(output.join("metrics.txt"), &report)?;
    print!("{report}");
    result
}
