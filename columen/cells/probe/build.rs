//! Hand the linker the program's layout, for the machine it runs on, and
//! write down the hash of a file that the loader will know.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let here = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg-bins=-T{here}/../program.ld");
        println!("cargo:rustc-link-arg-bins=--no-pie");
    }
    println!("cargo:rerun-if-changed=../program.ld");
    // It has cells begun that are never whole, and they are to have the name
    // of a file on the loader's list: the log's.
    println!("cargo:rerun-if-env-changed=COLUMEN_CELL_LOG");
    let named = match std::env::var("COLUMEN_CELL_LOG") {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            let hash = columen_sha256::Sha256::of(&std::fs::read(path)?);
            format!(
                "{:?}",
                hash.as_chunks::<8>()
                    .0
                    .iter()
                    .map(|w| u64::from_le_bytes(*w))
                    .collect::<Vec<_>>()
            )
        }
        Err(_) => "compile_error!(\"COLUMEN_CELL_LOG names the program of the log\")".to_owned(),
    };
    let text =
        format!("/// The hash of the log's program.\npub const LISTED: [u64; 4] = {named};\n");
    let to = std::path::Path::new(&std::env::var("OUT_DIR")?).join("LISTED.rs");
    Ok(std::fs::write(to, text)?)
}
