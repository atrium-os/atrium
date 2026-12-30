//! Hand the linker the program's layout, and take in the files of the
//! cells that the plan starts.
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
    let mut files = file("LOG", "COLUMEN_CELL_LOG", machine)?;
    if env::var_os("CARGO_FEATURE_TRIAL").is_some() {
        files += &file("TRIAL", "COLUMEN_CELL_TRIAL", machine)?;
        files += &file("STORE", "COLUMEN_CELL_STORE", machine)?;
        files += &file("DISK", "COLUMEN_CELL_DISK", machine)?;
        files += &file("DEVICES", "COLUMEN_CELL_DEVICES", machine)?;
    }
    let to = Path::new(&env::var("OUT_DIR")?).join("FILES.rs");
    Ok(fs::write(to, files)?)
}

/// A `static` of this name with the bytes of the file that the variable
/// names. One byte for a build that is only to be linted on a host.
fn file(name: &str, variable: &str, machine: bool) -> Result<String, Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed={variable}");
    let bytes = match env::var(variable) {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            format!("include_bytes!({:?})", fs::canonicalize(path)?)
        }
        Err(_) if !machine => "&[0]".to_owned(),
        // An error of the program's build alone: the library, which the
        // cells are built with, takes in no file.
        Err(_) => format!("compile_error!(\"{variable} names the program of a cell\")"),
    };
    Ok(format!(
        "/// The file of `{variable}`.\npub static {name}: &[u8] = {bytes};\n"
    ))
}
