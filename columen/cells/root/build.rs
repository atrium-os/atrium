//! Hand the linker the program's layout, and take in the programs of
//! the cells the root task starts, each cut into its segments.
use columen_elf::{Image, Machine, Use};
use std::error::Error;
use std::fmt::Write as _;
use std::path::Path;
use std::{env, fs};

/// Where a cell's program may lie: from where it is linked up to the
/// pages the root task puts beside it (`columen_place::making::STACK`).
const LOW: u64 = 0x20_0000;
const HIGH: u64 = 0x4000_0000;

fn main() -> Result<(), Box<dyn Error>> {
    let here = env::var("CARGO_MANIFEST_DIR")?;
    let machine = env::var("CARGO_CFG_TARGET_OS")? == "none";
    if machine {
        println!("cargo:rustc-link-arg-bins=-T{here}/../program.ld");
        println!("cargo:rustc-link-arg-bins=--no-pie");
    }
    println!("cargo:rerun-if-changed=../program.ld");
    take_in("MEMORY", "COLUMEN_CELL_MEMORY", machine)?;
    take_in("LOADER_IMAGE", "COLUMEN_CELL_LOADER", machine)?;
    take_in("SCHEDULER_IMAGE", "COLUMEN_CELL_SCHEDULER", machine)?;
    take_in("SUPERVISOR_IMAGE", "COLUMEN_CELL_SUPERVISOR", machine)?;
    hash("DEVICES_HASH", "COLUMEN_CELL_DEVICES")?;
    if env::var_os("CARGO_FEATURE_TEST_KERNEL").is_some() {
        take_in("PROBE", "COLUMEN_CELL_PROBE", machine)?;
        // Of the second part of the supervisor's test; whoever makes no such
        // test has no need to name it.
        let second = "COLUMEN_CELL_SUPERVISOR_NETWORK";
        println!("cargo:rerun-if-env-changed={second}");
        let named = match env::var_os(second) {
            Some(_) => second,
            None => "COLUMEN_CELL_SUPERVISOR",
        };
        take_in("SUPERVISOR_NETWORK_IMAGE", named, machine)?;
        whole("PROBE_FILE", "COLUMEN_CELL_PROBE")?;
        written_and_run("PROBE_FILE", "COLUMEN_CELL_PROBE")?;
    }
    Ok(())
}

/// Write `$OUT_DIR/<name>.rs`, the hash of the file the variable names, or
/// that there is none.
fn hash(name: &str, variable: &str) -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed={variable}");
    let hash = match env::var(variable) {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            Some(columen_sha256::Sha256::of(&fs::read(path)?))
        }
        Err(_) => None,
    };
    let text = format!(
        "/// The hash of the file of {variable}, as it was when this was built.\n\
         pub const {name}: Option<[u8; 32]> = {hash:?};\n"
    );
    let to = Path::new(&env::var("OUT_DIR")?).join(format!("{name}.rs"));
    Ok(fs::write(to, text)?)
}

/// Write `$OUT_DIR/<name>.rs`, the bytes of the file the variable
/// names, or none.
fn whole(name: &str, variable: &str) -> Result<(), Box<dyn Error>> {
    let (bytes, file) = match env::var(variable) {
        Ok(path) => (
            format!("include_bytes!({:?})", fs::canonicalize(&path)?),
            fs::read(path)?,
        ),
        Err(_) => ("&[]".to_owned(), Vec::new()),
    };
    let text = format!(
        "/// The file of {variable}, as it was when this was built.\n\
         pub static {name}: &[u8] = {bytes};\n\
         /// What it is called to the loader.\n\
         pub const {name}_NAMED: Named = Named {{ length: {}, hash: {:?} }};\n",
        file.len(),
        columen_sha256::Sha256::of(&file),
    );
    fs::write(
        Path::new(&env::var("OUT_DIR")?).join(format!("{name}.rs")),
        text,
    )?;
    Ok(())
}

/// Add to `$OUT_DIR/<name>.rs` the same file with its first segment to be
/// written and run: which byte that changes and to what, and its name to the
/// loader.
fn written_and_run(name: &str, variable: &str) -> Result<(), Box<dyn Error>> {
    // Where the first program header has its flags, and all of them.
    let (at, all) = (68, 7);
    let mut file = env::var(variable).map_or(Ok(Vec::new()), fs::read)?;
    if let Some(byte) = file.get_mut(at) {
        *byte = all;
    }
    let to = Path::new(&env::var("OUT_DIR")?).join(format!("{name}.rs"));
    let mut text = fs::read_to_string(&to)?;
    text += &format!(
        "/// The byte that makes its first segment one to be written and run.\n\
         pub const WRITTEN_AND_RUN: (usize, u8) = ({at}, {all});\n\
         /// What it is called to the loader then.\n\
         pub const WRITTEN_AND_RUN_NAMED: Named = Named {{ length: {}, hash: {:?} }};\n",
        file.len(),
        columen_sha256::Sha256::of(&file),
    );
    Ok(fs::write(to, text)?)
}

/// Write `$OUT_DIR/<name>.rs`, the program in the file the variable
/// names as a `columen_place::Image`. Without the variable it is an
/// image of nothing, for a build that is only to be tested or linted
/// on a host; a build for the machine is refused.
fn take_in(name: &str, variable: &str, machine: bool) -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed={variable}");
    let out = env::var("OUT_DIR")?;
    let out = Path::new(&out);
    let mut entry = 0;
    let mut segments = String::new();
    match env::var(variable) {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            let file = fs::read(&path)?;
            // The machine this is built for, whichever builds it.
            let of = match env::var("CARGO_CFG_TARGET_ARCH")?.as_str() {
                "x86_64" => Machine::X86_64,
                "aarch64" => Machine::Aarch64,
                other => return Err(format!("no program for {other}").into()),
            };
            let image = Image::read_for(of, file.as_slice(), LOW, HIGH)
                .map_err(|e| format!("{path}: {e:?}"))?;
            entry = image.entry;
            for (n, s) in image.segments().enumerate() {
                let end = s.offset.checked_add(s.filled).ok_or("too long")?;
                let bytes = file.get(s.offset..end).ok_or("too short")?;
                let part = out.join(format!("{name}-{n}.bin"));
                fs::write(&part, bytes)?;
                let access = match s.to {
                    Use::Read => "Read",
                    Use::Write => "Write",
                    Use::Run => "Exec",
                };
                writeln!(
                    segments,
                    "columen_place::Segment {{ at: {}, size: {}, bytes: include_bytes!({part:?}), access: columen_abi::Access::{access} }},",
                    s.at, s.bytes
                )?;
            }
        }
        Err(_) if !machine => {}
        Err(_) => return Err(format!("{variable} names the program to take in").into()),
    }
    let text = format!(
        "/// The program of {variable}, as it was when this was built.\n\
         pub static {name}: Image<'static> = Image {{ entry: {entry}, segments: &[{segments}] }};\n"
    );
    fs::write(out.join(format!("{name}.rs")), text)?;
    Ok(())
}
