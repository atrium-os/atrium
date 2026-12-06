fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "freebsd" {
        // Set DT_SONAME on libperegrinus.so.1 for Opifex shared-runtime verification
        // and dynamic linking by bin/launch.
        println!("cargo:rustc-cdylib-link-arg=-soname=libperegrinus.so.1");
    }
}
