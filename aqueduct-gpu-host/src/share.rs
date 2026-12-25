//! How many threads the CPU backend draws with.
//!
//! An executor jail's `[resources] cpu` becomes an rctl `pcpu` limit, and
//! that limit does not slow a process that is over it: the kernel stops
//! the process for a second at a time until its average is back under. A
//! backend that draws on every processor under a one-processor limit
//! therefore stands still for most of each second. So the executor draws
//! with as many threads as its share covers and never crosses the limit.

use std::sync::OnceLock;

/// The largest share a manifest may state: far above any machine, and
/// small enough that the arithmetic below cannot overflow.
const MAX_SHARE: u32 = 1 << 20;

static THREADS: OnceLock<usize> = OnceLock::new();

/// Threads for a share in percent of one processor on a machine with
/// `processors`: one for each whole processor the share covers, at least
/// one, and no more than the machine has. No stated share is no limit.
pub fn threads_for(share: Option<u32>, processors: usize) -> usize {
    let processors = processors.max(1);
    match share {
        None => processors,
        Some(percent) => usize::try_from(percent.min(MAX_SHARE) / 100).unwrap_or(1).clamp(1, processors),
    }
}

/// The `[resources] cpu` of a bundle manifest. A manifest that does not
/// parse states no share.
pub fn manifest_share(text: &str) -> Option<u32> {
    portcullis_toml::Manifest::from_str(text).ok()?.resources?.cpu
}

/// Fix the thread count for this process, once, before any drawing: the
/// compute path reads it and the rasteriser's pool is built to it. Returns
/// the count in force.
pub fn settle(share: Option<u32>) -> usize {
    let processors = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let threads = *THREADS.get_or_init(|| threads_for(share, processors));
    // A pool that already exists was built by an earlier call, to the same
    // count; nothing else in this crate builds one.
    let _ = rayon::ThreadPoolBuilder::new().num_threads(threads).build_global();
    threads
}

/// The thread count in force: what [`settle`] fixed, or every processor
/// when nothing stated a share.
pub fn threads() -> usize {
    *THREADS.get_or_init(|| std::thread::available_parallelism().map_or(1, std::num::NonZero::get))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_buys_whole_processors_and_never_fewer_than_one_or_more_than_the_machine() {
        assert_eq!(threads_for(None, 8), 8);
        assert_eq!(threads_for(Some(100), 8), 1);
        assert_eq!(threads_for(Some(250), 8), 2);
        assert_eq!(threads_for(Some(400), 4), 4);
        assert_eq!(threads_for(Some(1600), 4), 4);
        assert_eq!(threads_for(Some(0), 4), 1);
        assert_eq!(threads_for(Some(99), 4), 1);
        assert_eq!(threads_for(Some(u32::MAX), 4), 4);
        assert_eq!(threads_for(Some(300), 0), 1);
    }

    #[test]
    fn the_share_is_read_from_the_bundle_manifest() {
        let manifest = |resources: &str| {
            format!("[app]\nid = \"org.example.gpu\"\nname = \"x\"\nversion = \"1\"\nentry = \"bin/x\"\n{resources}")
        };
        assert_eq!(manifest_share(&manifest("\n[resources]\nmemory = \"1G\"\ncpu = 200\n")), Some(200));
        assert_eq!(manifest_share(&manifest("\n[resources]\nmemory = \"1G\"\n")), None);
        assert_eq!(manifest_share(&manifest("")), None);
        assert_eq!(manifest_share("not a manifest"), None);
    }
}
