use crate::{
    fixture::{self, HEIGHT, WIDTH},
    reference, wire, Result,
};
use std::{fmt::Write as _, fs, io::Write as _, path::Path};

pub struct Compared {
    pub raw: Vec<u8>,
    pub rgb: Vec<[f32; 3]>,
    pub primary: Vec<Option<usize>>,
}

pub fn compare(
    scene: &fixture::Fixture,
    dir: &Path,
    out: &Path,
    role: &str,
    version: u32,
    report: &mut String,
) -> Result<Compared> {
    let cpu = reference::render(scene, WIDTH, HEIGHT, 2);
    let size = WIDTH as usize * HEIGHT as usize * 16;
    let raw = wire::read_bounded(&dir.join(format!("frame-{version}.rgba32f-le")), size)?;
    if raw.len() != size {
        return Err("incomplete worker frame".into());
    }
    let mut reference = std::io::BufWriter::new(fs::File::create(out.join(format!(
        "{}-{version}.cpu.rgba64f-le",
        role.to_ascii_lowercase()
    )))?);
    let mut decoded = Vec::with_capacity(cpu.rgb.len());
    let mut max = 0_f64;
    let mut squared = 0.;
    for (pixel, want) in raw.chunks_exact(16).zip(&cpu.rgb) {
        let mut got = [0_f32; 4];
        for (ch, part) in got.iter_mut().zip(pixel.chunks_exact(4)) {
            *ch = f32::from_le_bytes(part.try_into()?);
        }
        if got[3] != 1. || !got.iter().all(|c| c.is_finite()) || !want.iter().all(|c| c.is_finite())
        {
            return Err("non-finite radiance or invalid alpha".into());
        }
        decoded.push([got[0], got[1], got[2]]);
        for ch in 0..3 {
            let err = (f64::from(got[ch]) - want[ch]).abs();
            max = max.max(err);
            squared += err * err;
            reference.write_all(&want[ch].to_le_bytes())?;
        }
        reference.write_all(&1_f64.to_le_bytes())?;
    }
    reference.flush()?;
    let rmse = (squared / (cpu.rgb.len() * 3) as f64).sqrt();
    writeln!(
        report,
        "{role} version={version} pixels={} finite_opaque=true max_abs={max:.9} rmse={rmse:.9}",
        cpu.rgb.len()
    )?;
    if max > 0.016 || rmse > 0.001 {
        return Err(format!("{role} version {version} exceeds tolerance").into());
    }
    Ok(Compared {
        raw,
        rgb: decoded,
        primary: cpu.primary_surface,
    })
}
