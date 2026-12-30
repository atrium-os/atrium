//! Hand the linker the program's layout, and write down the programs
//! the loader starts: the hash of each file that
//! `COLUMEN_LOADER_FILES` names, one path after the other with a colon
//! between. It names none for a system that has no cell to load, and
//! then every file is refused.
use columen_sha256::Sha256;
use std::error::Error;
use std::path::Path;
use std::{env, fs};

fn main() -> Result<(), Box<dyn Error>> {
    let here = env::var("CARGO_MANIFEST_DIR")?;
    if env::var("CARGO_CFG_TARGET_OS")? == "none" {
        println!("cargo:rustc-link-arg-bins=-T{here}/../program.ld");
        println!("cargo:rustc-link-arg-bins=--no-pie");
    }
    println!("cargo:rerun-if-changed=../program.ld");
    println!("cargo:rerun-if-env-changed=COLUMEN_LOADER_FILES");
    let to = Path::new(&env::var("OUT_DIR")?).join("ALLOWED.rs");
    let Ok(files) = env::var("COLUMEN_LOADER_FILES") else {
        // The program does not build then; the library, which others
        // use, has no list.
        let text = "compile_error!(\"COLUMEN_LOADER_FILES names the programs it starts\");\n";
        return Ok(fs::write(to, text)?);
    };
    let mut hashes = Vec::new();
    for path in files.split(':').filter(|path| !path.is_empty()) {
        println!("cargo:rerun-if-changed={path}");
        let file = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        hashes.push(Sha256::of(&file));
    }
    let text = format!("/// The files it starts.\nstatic ALLOWED: &[[u8; 32]] = &{hashes:?};\n");
    Ok(fs::write(to, text)?)
}
