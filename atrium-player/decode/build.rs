// Compile the C shims against the system's dav1d, libvpx, libopus and
// libvorbis (FreeBSD: multimedia/dav1d, multimedia/libvpx, audio/opus,
// audio/libvorbis; Linux: their -dev packages).
fn main() {
    let mut cc = cc::Build::new();
    cc.warnings(true).extra_warnings(true).flag_if_supported("-Wno-unused-parameter").flag_if_supported("-fstack-protector-strong");
    let video = std::env::var_os("CARGO_FEATURE_VIDEO").is_some();
    let libs: &[&str] = if video { &["dav1d", "vpx", "opus", "vorbis", "ogg"] } else { &["opus", "vorbis", "ogg"] };
    for &lib in libs {
        let l = pkg_config::Config::new().probe(lib).unwrap_or_else(|e| panic!("{lib}: {e}"));
        for p in l.include_paths {
            // Homebrew's opus.pc reports `.../include/opus`, while shim/opus.c
            // includes `<opus/opus_multistream.h>`. Include the parent too.
            if p.file_name().is_some_and(|n| n == "opus") {
                if let Some(parent) = p.parent() {
                    cc.include(parent);
                }
            }
            cc.include(p);
        }
    }
    let shims: &[&str] = if video { &["dav1d", "vpx", "opus", "vorbis"] } else { &["opus", "vorbis"] };
    for &f in shims {
        cc.file(format!("shim/{f}.c"));
        println!("cargo:rerun-if-changed=shim/{f}.c");
    }
    println!("cargo:rerun-if-changed=shim/shim.h");
    cc.compile("atrium_media_shim");
}
