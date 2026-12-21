//! The loader carries the kernel's image inside its own. Where the
//! image is comes from the environment, so that the two are always
//! built together by `scripts/columen-image.sh`.
fn main() {
    println!("cargo:rerun-if-env-changed=COLUMEN_KERNEL");
    match std::env::var("COLUMEN_KERNEL") {
        Ok(path) => println!("cargo:rerun-if-changed={path}"),
        Err(_) => {
            println!(
                "cargo:warning=COLUMEN_KERNEL is not set: build with scripts/columen-image.sh"
            );
        }
    }
}
