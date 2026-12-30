//! ludus-cook SCENE.gltf|SCENE.glb OUT [--environment R,G,B]
//! ludus-cook LEVEL.toml OUT [--beside FOLDER]
//!
//! Cooks a glTF scene, or a level (`ludus_level`), into `OUT/assets/` and `OUT/scene.ludus`.
//! The files a level is made of are beside it, or in FOLDER.

use std::path::Path;
use std::process::ExitCode;

use ludus_cook::{cook, cook_level, Options};

fn usage() -> ExitCode {
    eprintln!("usage: ludus-cook SCENE.gltf|SCENE.glb OUT [--environment R,G,B]\n       ludus-cook LEVEL.toml OUT [--beside FOLDER]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut options = Options::default();
    let (source, out) = match args.as_slice() {
        [source, out] => (source, out),
        [source, out, flag, value] if flag == "--environment" => {
            let parts: Vec<f32> = value.split(',').filter_map(|p| p.parse().ok()).collect();
            match parts.as_slice() {
                [r, g, b] if parts.iter().all(|x| (0.0..=1e6).contains(x)) => options.environment = [*r, *g, *b],
                _ => return usage(),
            }
            (source, out)
        }
        [source, out, flag, folder] if flag == "--beside" => {
            options.beside = Some(folder.into());
            (source, out)
        }
        _ => return usage(),
    };
    let (source, out) = (Path::new(source), Path::new(out));
    let level = source.extension().is_some_and(|kind| kind == "toml");
    // A level says its own sky, and a glTF file where its own files are.
    if args.len() != 2 && level != options.beside.is_some() {
        return usage();
    }
    match if level { cook_level(source, out, &options) } else { cook(source, out, &options) } {
        Ok(report) => {
            println!(
                "cooked {} models, {} geometries ({} bytes), {} textures ({} bytes), {} materials",
                report.index.models.len(),
                report.index.geometries.len(),
                report.geometry_bytes,
                report.index.textures.len(),
                report.texture_bytes,
                report.index.materials.len(),
            );
            // Said only for a scene that has them, so that a scene without
            // reads as it always did.
            if !report.index.skins.is_empty() || !report.index.clips.is_empty() {
                println!(
                    "cooked {} skins, {} clips ({} bytes)",
                    report.index.skins.len(),
                    report.index.clips.len(),
                    report.clip_bytes
                );
            }
            if report.stages != 0 {
                println!("cooked {} surface stages ({} bytes)", report.stages, report.stage_bytes);
            }
            if !report.index.settings.is_empty() {
                println!("cooked {} values", report.index.settings.len());
            }
            for note in &report.notes {
                println!("left out: {note}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ludus-cook: {e}");
            ExitCode::FAILURE
        }
    }
}
