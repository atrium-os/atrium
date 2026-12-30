//! Every shader of the renderer, put through the iGPU executor's
//! compiler on the host, so that one it refuses is found here and not
//! on a booted guest. `cloud-vm.sh test ludus-igpu` runs it before it
//! boots; by hand: `cargo run --release --example igpu_shaders`.
//! It is not among the tests because it is about one GPU's compiler,
//! and the tests are run on every device.
//!
//! This is the compiler's own chain (front end, GIR, its passes, and
//! for a fragment shader the gfx1036 back end with default options),
//! not the executor's whole pipeline path: a vertex shader stops after
//! the passes, since its back end needs a pipeline's vertex layout.
//! A pass here is necessary for the iGPU, not sufficient.

use atrium_rdna4_compiler::{compile_with, Options, Target};

/// Compiles one shader; for a fragment shader, how many words of machine
/// code it came to and how many registers a pixel it uses.
fn compiled(bytes: &[u8]) -> Result<Option<(usize, u32)>, String> {
    let options = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let module = atrium_spv_frontend::translate_with_options(bytes, &options).map_err(|e| format!("front end: {e:?}"))?;
    let mut function = atrium_gir::build::build(&module, 0).map_err(|e| format!("GIR: {e:?}"))?;
    atrium_gir::passes::optimize(&mut function);
    if function.stage == atrium_gir::Stage::Fragment {
        let binary = compile_with(&function, &Options { target: Target::Gfx1036, ..Default::default() })
            .map_err(|e| format!("gfx1036: {e:?}"))?;
        return Ok(Some((binary.code.len(), binary.vgprs)));
    }
    Ok(None)
}

fn shaders() -> Vec<(String, Vec<u8>)> {
    let dir = std::env::var("LUDUS_SHADERS").unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/shaders").into());
    let mut found = Vec::new();
    // And those of a probe, where `PROBE=1 shaders/build.sh` left them.
    for part in std::iter::once(String::new()).chain((1..ludus_render::PROBES.len()).map(|n| format!("probe/{n}/"))) {
        let dir = std::path::Path::new(&dir).join(&part);
        if !part.is_empty() && !dir.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&dir).expect("the shader directory") {
            let path = entry.expect("an entry").path();
            if path.extension().is_some_and(|e| e == "spv") {
                let name = path.file_name().expect("a name").to_string_lossy();
                found.push((format!("{part}{name}"), std::fs::read(&path).expect("a shader")));
            }
        }
    }
    found.sort();
    found
}

fn main() {
    let shaders = shaders();
    // Fewer than the renderer loads would mean shaders/build.sh has not
    // run; LUDUS_SHADERS_ANY takes a directory of any shaders.
    if std::env::var_os("LUDUS_SHADERS_ANY").is_none() && shaders.len() < 26 {
        eprintln!("{} compiled shaders found; run shaders/build.sh", shaders.len());
        std::process::exit(2);
    }
    // With LUDUS_SHADERS_SIZES set, each fragment shader's size is said
    // too, and how long this host took to compile it: a first look at what
    // a pixel costs and what a pipeline does, before any run.
    let sizes = std::env::var_os("LUDUS_SHADERS_SIZES").is_some();
    let mut refused = Vec::new();
    for (name, bytes) in &shaders {
        let began = std::time::Instant::now();
        let made = compiled(bytes);
        let ms = began.elapsed().as_millis();
        match made {
            Ok(Some((words, registers))) if sizes => println!("{name}: {words} words, {registers} registers a pixel, {ms} ms"),
            Ok(None) if sizes => println!("{name}: {ms} ms to the back end"),
            Ok(_) => {}
            Err(why) => refused.push(format!("{name}: {why}")),
        }
    }
    println!("{} shaders, {} refused by the iGPU's compiler", shaders.len(), refused.len());
    if !refused.is_empty() {
        eprintln!("{}", refused.join("\n"));
        std::process::exit(1);
    }
}
