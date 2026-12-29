//! Hand the linker the program's layout, and name the file of the cells
//! that the plan of the boot test starts.
use std::error::Error;
use std::path::Path;
use std::{env, fs};

fn main() -> Result<(), Box<dyn Error>> {
    let here = env::var("CARGO_MANIFEST_DIR")?;
    let machine = env::var("CARGO_CFG_TARGET_OS")? == "none";
    if machine {
        println!("cargo:rustc-link-arg-bins=-T{here}/../program.ld");
        println!("cargo:rustc-link-arg-bins=--no-pie");
    }
    println!("cargo:rerun-if-changed=../program.ld");
    println!("cargo:rerun-if-env-changed=COLUMEN_CELL_TRIAL");
    if env::var_os("CARGO_FEATURE_TRIAL").is_none() {
        return Ok(());
    }
    // One byte for a build that is only to be linted on a host.
    let bytes = match env::var("COLUMEN_CELL_TRIAL") {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            format!("include_bytes!({:?})", fs::canonicalize(path)?)
        }
        Err(_) if !machine => "&[0]".to_owned(),
        Err(_) => return Err("COLUMEN_CELL_TRIAL names the program of the trial's cells".into()),
    };
    let to = Path::new(&env::var("OUT_DIR")?).join("TRIAL.rs");
    let text =
        format!("/// The file of every cell of the trial.\nstatic TRIAL: &[u8] = {bytes};\n");
    Ok(fs::write(to, text)?)
}
