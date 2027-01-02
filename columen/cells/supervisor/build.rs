//! Hand the linker the program's layout, and take in the files of the
//! cells that the plan starts, or the hashes of those in the store.
use columen_sha256::Sha256;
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
    let is = |feature| env::var_os(feature).is_some();
    let (trial, network) = (is("CARGO_FEATURE_TRIAL"), is("CARGO_FEATURE_TRIAL_NETWORK"));
    if trial || network {
        files += &file("TRIAL", "COLUMEN_CELL_TRIAL", machine)?;
        files += &file("NET", "COLUMEN_CELL_NET", machine)?;
        files += &file("DEVICES", "COLUMEN_CELL_DEVICES", machine)?;
    }
    if network {
        files += &file("FILTER", "COLUMEN_CELL_FILTER", machine)?;
        files += &file("UPLINK", "COLUMEN_CELL_UPLINK", machine)?;
        files += &file("STACK", "COLUMEN_CELL_STACK", machine)?;
        files += &file("NAMES", "COLUMEN_CELL_NAMES", machine)?;
    }
    if trial {
        files += &file("STORE", "COLUMEN_CELL_STORE", machine)?;
        files += &file("DISK", "COLUMEN_CELL_DISK", machine)?;
        files += &file("PARTS", "COLUMEN_CELL_PARTS", machine)?;
        files += &file("FAT", "COLUMEN_CELL_FAT", machine)?;
        files += &file("FETCH", "COLUMEN_CELL_FETCH", machine)?;
        files += &stored("STORED", "COLUMEN_CELL_STORED", machine)?;
        files += &stored("SPOILED", "COLUMEN_CELL_SPOILED", machine)?;
        files += &stored("ABSENT", "COLUMEN_CELL_ABSENT", machine)?;
    }
    let to = Path::new(&env::var("OUT_DIR")?).join("FILES.rs");
    Ok(fs::write(to, files)?)
}

/// A `Program` with the bytes of its file.
fn file(name: &str, variable: &str, machine: bool) -> Result<String, Box<dyn Error>> {
    program(name, variable, machine, true)
}

/// Likewise without them: the file is in the store.
fn stored(name: &str, variable: &str, machine: bool) -> Result<String, Box<dyn Error>> {
    program(name, variable, machine, false)
}

/// A `Program` of this name, for the file that the variable names, and
/// whether its bytes are to be inside. One byte for a build that is only to be linted on a host.
fn program(
    name: &str,
    variable: &str,
    machine: bool,
    inside: bool,
) -> Result<String, Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed={variable}");
    let (bytes, file) = match env::var(variable) {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            let bytes = format!("include_bytes!({:?})", fs::canonicalize(&path)?);
            (bytes, fs::read(path)?)
        }
        Err(_) if !machine => ("&[0]".to_owned(), vec![0]),
        // An error of the program's build alone: the library, which the
        // cells are built with, takes in no file.
        Err(_) => (
            format!("compile_error!(\"{variable} names the program of a cell\")"),
            Vec::new(),
        ),
    };
    let bytes = if inside {
        format!("Some({bytes})")
    } else {
        "None".to_owned()
    };
    Ok(format!(
        "/// The file of `{variable}`.\n\
         pub const {name}: columen_supervisor::plan::Program = columen_supervisor::plan::Program {{\n\
             named: columen_loader::client::Named {{ length: {}, hash: {:?} }},\n\
             bytes: {bytes},\n\
         }};\n",
        file.len(),
        Sha256::of(&file),
    ))
}
