//! The files a bundle carries under `assets/`: what `cargo atrium bundle`
//! takes from a project and what portcullisd takes for a Run, by one rule.

/// The most files under `assets/`.
pub const MAX_FILES: usize = 4096;
/// The most folders, `assets/` itself among them.
pub const MAX_DIRS: usize = 512;
/// The most bytes its files may hold together.
pub const MAX_BYTES: u64 = 256 << 20;

/// A name in an asset's path that atrium-assets can open. One that starts
/// with a dot is no asset: it is left out of the bundle, not refused.
pub fn valid_part(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && name.len() <= 255
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
