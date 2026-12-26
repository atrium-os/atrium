//! Hand the linker the kernel's layout.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    println!("cargo:rustc-link-arg=-T{dir}/kernel.ld");
    println!("cargo:rustc-link-arg=--no-pie");
    println!("cargo:rerun-if-changed=kernel.ld");
    // What the compiler that builds this crate says it is, for the
    // kernel to print at boot: every log then says which compiler made
    // the image that ran (review finding C-K-1).
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let version = std::process::Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty() && text.is_ascii())
        .unwrap_or_else(|| "a compiler that did not say".into());
    println!("cargo:rustc-env=COLUMEN_BUILT_BY={version}");
    println!("cargo:rerun-if-env-changed=RUSTUP_TOOLCHAIN");
    println!("cargo:rerun-if-env-changed=RUSTC");
}
