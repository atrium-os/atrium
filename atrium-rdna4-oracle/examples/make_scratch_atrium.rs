//! Write GFX12 scratch calibration jobs placed inside the 256 MiB /dev/atrium-gpu0 VM window.
use atrium_rdna4_oracle::cases::{scratch_isolation_at, scratch_layout_at, SCRATCH_WAVES};
use std::path::PathBuf;

const ATRIUM_CODE_VA: u64 = 0x1000_0000;
const ATRIUM_DATA_VA: u64 = 0x1010_0000;
const ATRIUM_SCRATCH_VA: u64 = 0x1100_0000;

fn main() {
    let out = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "scratch-jobs".into()));
    let cases = [
        scratch_layout_at(ATRIUM_CODE_VA, ATRIUM_SCRATCH_VA),
        scratch_isolation_at(SCRATCH_WAVES, ATRIUM_CODE_VA, ATRIUM_DATA_VA, ATRIUM_SCRATCH_VA),
        scratch_isolation_at(512, ATRIUM_CODE_VA, ATRIUM_DATA_VA, ATRIUM_SCRATCH_VA),
    ];
    for c in &cases {
        let d = out.join(&c.name);
        c.write_job(&d).expect("write scratch job");
        println!("{}", d.display());
    }
}
