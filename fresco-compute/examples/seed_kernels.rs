//! `seed_kernels amd64|arm64 <dir>`: Fresco's precompiled Tier-2 kernels for
//! an installed system of that kind, made on the build host. On the system
//! itself `fresco-renderer --seed-kernels` makes the same files.

use atrium_spv_backend_cranelift::Target;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (target, dir) = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["amd64", d] => (Target::X86_64FreeBSD, d),
        ["arm64", d] => (Target::Aarch64FreeBSD, d),
        _ => {
            eprintln!("usage: seed_kernels amd64|arm64 <dir>");
            std::process::exit(2);
        }
    };
    if let Err(e) = fresco_compute::tier2::Tier2::seed_cache_for(std::path::Path::new(dir), target) {
        eprintln!("seed_kernels: {e}");
        std::process::exit(1);
    }
}
