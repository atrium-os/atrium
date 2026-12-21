//! Pictures of the screen handed to apps (screenshot.md §3.2): the
//! route is portcullis_policy::pictures; the descriptor is checked here.

use std::os::fd::OwnedFd;

pub use portcullis_policy::pictures::*;

/// Whether `fd` holds exactly a `width` x `height` picture.
pub fn check_size(fd: &OwnedFd, width: u32, height: u32) -> Result<(), String> {
    let f = std::fs::File::from(fd.try_clone().map_err(|e| e.to_string())?);
    let len = f.metadata().map_err(|e| format!("fstat: {e}"))?.len();
    let want = u64::from(width) * u64::from(height) * 4;
    if len != want {
        return Err(format!("{len} bytes for a {width} x {height} picture"));
    }
    Ok(())
}
