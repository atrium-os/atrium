use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=PEREGRINUS_LIB_DIR");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var_os("CARGO_CFG_KANI").is_some()
        || std::env::var_os("CARGO_CFG_MIRI").is_some()
    {
        return;
    }

    let target = std::env::var("TARGET").unwrap_or_default();
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".to_owned());
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
    );

    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("PEREGRINUS_LIB_DIR") {
        candidates.push(PathBuf::from(explicit));
    }
    if let Some(parent) = manifest_dir.parent() {
        candidates.push(
            parent
                .join("peregrinus-runtime")
                .join("target")
                .join(&target)
                .join(&profile),
        );
        candidates.push(parent.join("peregrinus-runtime").join("target").join(&profile));
    }

    let lib_dir = candidates
        .into_iter()
        .find(|dir| dir.join("libperegrinus.so").exists() || dir.join("libperegrinus.dylib").exists())
        .expect(
            "libperegrinus shared library not found; build peregrinus-runtime first or set PEREGRINUS_LIB_DIR",
        );

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=peregrinus");
    if target_os == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    }
}
