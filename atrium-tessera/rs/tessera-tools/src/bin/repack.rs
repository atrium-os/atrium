#![deny(clippy::undocumented_unsafe_blocks)]

//! tessera-repack — offline, CRASH-SAFE meta-reserve recovery.
//!
//! The metadata-reserve bump pointer only ever advances: under sustained
//! commit churn (esp. with many retained snapshots) it can climb to the reserve
//! ceiling and stay there, leaving the volume permanently dependent on the
//! recycle free-list with no bump headroom. This tool recovers that state
//! OFFLINE (volume must be UNMOUNTED): it retires all retained snapshots, then
//! rewrites the four live metadata trees (inode / pack-registry / free-extent /
//! quota) compactly and lowers the bump to the compacted frontier. Data (packs /
//! file content) is untouched — only metadata b-tree nodes move, and only
//! snapshot *history* is dropped.
//!
//! CRASH-SAFE. Every compacted tree is written ONLY to reserve sectors the
//! current committed superblock does not reference, then sealed with an atomic
//! dual-SB commit_roots. So a crash at any point leaves the committed SB pointing
//! at intact trees — either the original state or a fully-compacted one, never a
//! half-overwritten mix. The device is opened O_SYNC, so every node write is
//! durable before the SB write that references it. Concretely:
//!   - Live node-set: walk the four current roots, collecting every node sector.
//!   - Phase B (fast path / resume): if the compacted trees fit in the free
//!     prefix [reserve_start, lowest_live_node), build them there and commit —
//!     one atomic step, bump reclaimed to the compacted frontier. A build that
//!     doesn't fit touches only free sectors and never commits, so it is a
//!     harmless no-op that falls through to:
//!   - Phase A (stage): build the compacted trees in the free headroom above the
//!     current bump, commit (this retires snapshots and points the roots at the
//!     staged copy). Now the entire low region is unreferenced, so a second
//!     Phase-B build+commit compacts to the reserve start and lowers the bump.
//! A crash between the two commits leaves a consistent (snapshots-retired) volume
//! that a re-run finishes via Phase B. If neither the free prefix nor the
//! headroom can hold the compacted trees (a live node sits low AND the reserve is
//! maxed), the crash-safe path can't run: the tool refuses unless --force is
//! given (old in-place overwrite — NOT crash-safe, back up first).
//!
//! Gated behind -y/--apply; without it, this only reports the current reserve
//! state.

use std::process::ExitCode;
use tessera_sys::*;
use tessera_tools::{
    fd_of, game_mode::defer_if_background, make_io, open_file_ro, open_file_rw, rebuild_blob_index,
    DiskCtx,
};

/// Read every (key, value) of a b-tree into RAM. Empty vec if root == 0.
fn read_tree(io: &tessera_block_io_t, root: u64, kind: u8, ksz: u32, vsz: u32)
    -> Result<Vec<(Vec<u8>, Vec<u8>)>, String>
{
    if root == 0 { return Ok(Vec::new()); }
    let mut out = Vec::new();
    // SAFETY: `io` points to a valid `DiskCtx`; tree and cursor are freed before returning.
    unsafe {
        let t = tessera_btree_open(io, root, kind, ksz, vsz);
        if t.is_null() { return Err(format!("open tree kind={kind} root={root}")); }
        let c = tessera_btree_seek_first(t);
        if !c.is_null() {
            loop {
                let mut key = vec![0u8; ksz as usize];
                let mut val = vec![0u8; vsz as usize];
                if tessera_btree_cursor_get(c, key.as_mut_ptr(), val.as_mut_ptr()) != 0 {
                    break;
                }
                out.push((key, val));
                if tessera_btree_cursor_next(c) != 0 { break; }
            }
            tessera_btree_cursor_free(c);
        }
        tessera_btree_close(t);
    }
    Ok(out)
}

/// Collect every node sector of a b-tree (internal + leaf) into `out`.
extern "C" fn collect_cb(ctx: *mut std::ffi::c_void, sector: u64) -> i32 {
    if ctx.is_null() { return -1; }
    // SAFETY: `ctx` is a valid non-null `*mut Vec<u64>` passed to `tessera_btree_walk_nodes`.
    unsafe { (*(ctx as *mut Vec<u64>)).push(sector); }
    0
}
fn live_nodes(io: &tessera_block_io_t, root: u64, kind: u8, ksz: u32, vsz: u32,
    out: &mut Vec<u64>) -> Result<(), String>
{
    if root == 0 { return Ok(()); }
    // SAFETY: `io` points to a valid `DiskCtx` and `out` outlives the synchronous `walk_nodes` call.
    unsafe {
        let t = tessera_btree_open(io, root, kind, ksz, vsz);
        if t.is_null() { return Err(format!("open tree kind={kind} root={root}")); }
        let ctx = out as *mut Vec<u64> as *mut std::ffi::c_void;
        let rc = tessera_btree_walk_nodes(t, Some(collect_cb), ctx);
        tessera_btree_close(t);
        if rc != 0 { return Err(format!("walk_nodes kind={kind} rc={rc}")); }
    }
    Ok(())
}

/// Create a fresh b-tree (allocating nodes from ctx.bump) and insert all
/// entries. Returns the compacted root. If `existed` is false (old root was 0)
/// the tree is left absent (root 0). Returns Err if the bump allocator hit its
/// cap mid-build — the caller treats that as "did not fit here".
fn write_tree(io: &tessera_block_io_t, existed: bool, kind: u8, ksz: u32, vsz: u32,
    entries: &[(Vec<u8>, Vec<u8>)]) -> Result<u64, String>
{
    if !existed { return Ok(0); }
    // SAFETY: `io` points to a valid `DiskCtx`; `keys`/`vals` hold `n` contiguous entries of `ksz`/`vsz`.
    unsafe {
        let mut root: u64 = 0;
        let t = tessera_btree_create(io, kind, ksz, vsz, &mut root);
        if t.is_null() { return Err("create tree: bump cap".into()); }
        if !entries.is_empty() {
            // Bulk bottom-up build from the sorted cursor order — far less node
            // churn than per-entry put (which leaks transient split nodes into
            // the bump-only allocator and can inflate the compacted tree past
            // the original). Pack keys contiguously, then values.
            let n = entries.len();
            let mut keys = Vec::with_capacity(n * ksz as usize);
            let mut vals = Vec::with_capacity(n * vsz as usize);
            for (k, v) in entries { keys.extend_from_slice(k); vals.extend_from_slice(v); }
            let mut nr = root;
            let rc = tessera_btree_put_sorted_batch(t, keys.as_ptr(), vals.as_ptr(),
                n as u32, &mut nr);
            if rc != 0 { tessera_btree_close(t); return Err(format!("batch kind={kind} rc={rc}")); }
            root = nr;
        }
        tessera_btree_close(t);
        Ok(root)
    }
}

/// The live metadata trees, read into RAM.
///
/// ★ The dead-extent tree (#115) is one of these. It was omitted when it was
/// added, so repack rewrote the reserve on top of its nodes while leaving
/// sb.dead_extent_root pointing at them — reproducible in one command on a
/// fresh volume: root 268 survived, sector 268 came back a blob-index node.
/// A tree that lives in the reserve MUST be in this struct.
struct Trees {
    inodes: Vec<(Vec<u8>, Vec<u8>)>,
    packs:  Vec<(Vec<u8>, Vec<u8>)>,
    frees:  Vec<(Vec<u8>, Vec<u8>)>,
    quotas: Vec<(Vec<u8>, Vec<u8>)>,
    deads:  Vec<(Vec<u8>, Vec<u8>)>,
    existed: (bool, bool, bool, bool, bool),
}

/// The compacted roots + the bump frontier after building.
struct Built { inode: u64, pack: u64, free: u64, quota: u64, dead: u64, bump: u64 }

/// Build all four compacted trees starting at `start`, capped at `cap`
/// (allocations restricted to [start, cap)). Returns the roots + new frontier,
/// or Err if any tree overran the cap (i.e. the compacted set does not fit in
/// [start, cap)). On Err only sectors in [start, cap) were touched.
///
/// `ctxp` is a raw pointer to the same DiskCtx `io` was built over. We access it
/// only through the raw pointer here — NOT through a `&mut DiskCtx` — because
/// `io`'s alloc callback mutates the same DiskCtx through its own raw pointer
/// during the (opaque) FFI build. A `&mut` binding held across those calls would
/// be `noalias`, letting the compiler cache `bump` and miss disk_alloc's
/// advance (which silently set the committed bump below the live trees).
fn build_all(io: &tessera_block_io_t, ctxp: *mut DiskCtx, start: u64, cap: u64, t: &Trees)
    -> Result<Built, String>
{
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    unsafe { (*ctxp).bump.set(start); (*ctxp).bump_max = cap; }
    let inode = write_tree(io, t.existed.0, TESSERA_BTREE_KIND_INODE,   4,  TESSERA_INODE_RECORD_SIZE,   &t.inodes)?;
    let pack  = write_tree(io, t.existed.1, TESSERA_BTREE_KIND_PACK_REG, 16, TESSERA_REGISTRY_ENTRY_SIZE, &t.packs)?;
    let free  = write_tree(io, t.existed.2, TESSERA_BTREE_KIND_FREE_EXT, 8,  8,                           &t.frees)?;
    let quota = write_tree(io, t.existed.3, TESSERA_BTREE_KIND_QUOTA,    8,  128,                         &t.quotas)?;
    let dead  = write_tree(io, t.existed.4, TESSERA_BTREE_KIND_DEAD_EXT, 8,  24,                          &t.deads)?;
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    let bump = unsafe { (*ctxp).bump.get() };
    Ok(Built { inode, pack, free, quota, dead, bump })
}

/// Build ONE tree into [start, cap). Same aliasing discipline as build_all.
/// Returns (root, frontier), or Err if it overran the window — in which case
/// only sectors inside [start, cap) were touched.
fn build_one(io: &tessera_block_io_t, ctxp: *mut DiskCtx, start: u64, cap: u64,
    existed: bool, kind: u8, ksz: u32, vsz: u32, entries: &[(Vec<u8>, Vec<u8>)])
    -> Result<(u64, u64), String>
{
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    unsafe { (*ctxp).bump.set(start); (*ctxp).bump_max = cap; }
    let root = write_tree(io, existed, kind, ksz, vsz, entries)?;
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    let frontier = unsafe { (*ctxp).bump.get() };
    Ok((root, frontier))
}

/// Build ONE tree using EVERY free gap (#82d), not just one window. The
/// allocator draws from the list, so the build succeeds whenever the gaps
/// hold enough sectors IN TOTAL — reserve fragmentation stops mattering,
/// which is what makes the requirement O(slack) rather than O(largest tree).
/// Restores the allocator to plain-bump mode before returning either way.
fn build_one_gaps(io: &tessera_block_io_t, ctxp: *mut DiskCtx, gaps: &[(u64, u64)],
    cur_bump: u64, existed: bool, kind: u8, ksz: u32, vsz: u32,
    entries: &[(Vec<u8>, Vec<u8>)]) -> Result<(u64, u64), String>
{
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias; `gaps` borrow ends before `write_tree`.
    unsafe {
        (*ctxp).bump.set(cur_bump);
        *(*ctxp).gaps.borrow_mut() = gaps.to_vec();
    }
    let r = write_tree(io, existed, kind, ksz, vsz, entries);
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    let frontier = unsafe { (*ctxp).bump.get() };
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    unsafe { (*ctxp).gaps.borrow_mut().clear(); }
    r.map(|root| (root, frontier))
}

/// Maximal runs in [lo, hi) containing NO live node, widest first.
///
/// Staging may only write where a crash cannot hurt: a gap holds nothing the
/// committed superblock references, so an interrupted build there leaves the
/// volume exactly as it was. This is what lets a tree be rebuilt anywhere in
/// the reserve rather than only in the prefix or the tail.
fn free_gaps(live: &[u64], lo: u64, hi: u64) -> Vec<(u64, u64)> {
    let mut s: Vec<u64> = live.iter().copied().filter(|&x| x >= lo && x < hi).collect();
    s.sort_unstable();
    s.dedup();
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut cur = lo;
    for &n in &s {
        if n > cur { out.push((cur, n)); }
        cur = n + 1;
    }
    if cur < hi { out.push((cur, hi)); }
    out.sort_by_key(|&(a, b)| std::cmp::Reverse(b - a));
    out
}

/// Atomically commit the four compacted roots, retire snapshots, and set the
/// bump. `bump_exact` lowers the bump (repack reclaim); otherwise it only grows.
fn commit(v: *mut tessera_volume_t, io: &tessera_block_io_t, b: &Built, next_ino: u64, bump_exact: bool) -> Result<(), String> {
    let roots = tessera_commit_roots_t {
        inode_root:         b.inode,
        pack_registry_root: b.pack,
        free_extent_root:   b.free,
        quota_tree_root:    b.quota,
        snapshots_root:     0,          // retire all retained snapshots
        meta_reserve_bump:  b.bump,
        next_inode_no:      next_ino,
        blob_index_root:    0,          // reserve is rewritten — index dropped;
                                        // rebuild with tessera-reindex afterward
        // Repack MOVES this tree like the others, so it must write the new
        // root. Preserving the old value would point the SB at sectors this
        // very commit just recycled.
        dead_extent_root:   b.dead,
    };
    let mut flags = TESSERA_COMMIT_DEAD_EXTENT;
    if bump_exact { flags |= TESSERA_COMMIT_BUMP_EXACT; }
    // SAFETY: `v` is an open volume handle and `&roots` is valid.
    let rc = unsafe { tessera_volume_commit_roots_ex(v, &roots, flags) };
    if rc != 0 { return Err(format!("commit_roots rc={rc}")); }
    /*
     * #137: the new superblock is sealed, so the journal ring — which still
     * describes the trees this repack just MOVED — must not survive. The
     * kernel replays it at mount; its redo path had no generation guard, so a
     * leftover INODE_WRITE could restore an inode whose manifest_hash points
     * into sectors this repack recycled. For inode 2 that costs the entire
     * namespace. Format the ring: the committed SB is authoritative.
     */
    // SAFETY: `v` is an open volume handle.
    let start = unsafe { tessera_volume_journal_start(v) };
    // SAFETY: `v` is an open volume handle.
    let jlen  = unsafe { tessera_volume_journal_length(v) };
    if start != 0 && jlen != 0 {
        // SAFETY: `io` points to live `DiskCtx` for the journal format.
        let jrc = unsafe { tessera_journal_format(io, start, jlen) };
        if jrc != 0 {
            eprintln!("tessera-repack: WARNING — journal reset failed (rc={jrc}); \
the ring still holds records that predate this commit");
        }
    }
    Ok(())
}

/// Phase C (#82): bounded per-tree staging.
///
/// Phases A and B rebuild ALL FOUR trees into one window, so they need a
/// contiguous free run as large as the WHOLE live metadata set. That is why a
/// fixed emergency band cannot guarantee the crash-safe path works: the
/// requirement scales with live metadata, and no constant tracks it.
///
/// Moving ONE tree at a time drops the peak requirement to the LARGEST SINGLE
/// TREE, and each committed move frees that tree's old nodes for the next one,
/// so the space available grows as the pass proceeds. Any free gap will do, not
/// just the prefix or the tail — a gap holds nothing the committed SB
/// references, so an interrupted build there is a no-op and the crash-safety
/// argument is unchanged. Each commit publishes one new root alongside the
/// other three unchanged: every intermediate state is a valid volume.
///
/// Returns the number of trees moved.
fn stage_bounded(v: *mut tessera_volume_t, io: &tessera_block_io_t, ctxp: *mut DiskCtx,
    mr_start: u64, ceiling: u64, t: &Trees, next_ino: u64) -> Result<u32, String>
{
    let mut moved = 0u32;

    // Bounded because each iteration STRICTLY lowers the highest live node, and
    // that is a decreasing bounded integer. An earlier version simply moved the
    // first tree that fit anywhere and re-moved the same tree forever without
    // converging; requiring strict improvement is what makes this terminate.
    for _ in 0..64 {
        // SAFETY: `v` is an open volume handle.
        let (ir, pr, fr, qr, dr, cur_bump) = unsafe {(
            tessera_volume_inode_root(v), tessera_volume_pack_registry_root(v),
            tessera_volume_free_extent_root(v), tessera_volume_quota_tree_root(v),
            tessera_volume_dead_extent_root(v),
            tessera_volume_meta_reserve_bump(v),
        )};
        let specs: [(usize, u8, u32, u32, &Vec<(Vec<u8>, Vec<u8>)>, bool, u64); 5] = [
            (0, TESSERA_BTREE_KIND_INODE,    4,  TESSERA_INODE_RECORD_SIZE,   &t.inodes, t.existed.0, ir),
            (1, TESSERA_BTREE_KIND_PACK_REG, 16, TESSERA_REGISTRY_ENTRY_SIZE, &t.packs,  t.existed.1, pr),
            (2, TESSERA_BTREE_KIND_FREE_EXT, 8,  8,                           &t.frees,  t.existed.2, fr),
            (3, TESSERA_BTREE_KIND_QUOTA,    8,  128,                         &t.quotas, t.existed.3, qr),
            (4, TESSERA_BTREE_KIND_DEAD_EXT, 8,  24,                          &t.deads,  t.existed.4, dr),
        ];

        // Per-tree live sets: the victim is whichever tree owns the highest
        // live sector, since that is the one pinning the bump.
        let mut per: Vec<(usize, Vec<u64>)> = Vec::new();
        let mut all: Vec<u64> = Vec::new();
        for (idx, kind, ksz, vsz, _e, existed, root) in specs {
            let mut n = Vec::new();
            if existed { live_nodes(io, root, kind, ksz, vsz, &mut n)?; }
            all.extend_from_slice(&n);
            per.push((idx, n));
        }
        if all.is_empty() { break; }
        let Some(&(victim, _)) = per.iter()
            .filter(|(_, n)| !n.is_empty())
            .max_by_key(|(_, n)| n.iter().copied().max().unwrap_or(0))
            .map(|x| x) else { break };
        let victim_top = per[victim].1.iter().copied().max().unwrap_or(0);

        // Windows that hold nothing the committed SB references, lowest first:
        // a crash inside one is a no-op, which is what keeps this crash-safe.
        let mut gaps = free_gaps(&all, mr_start, ceiling);
        gaps.sort_by_key(|&(a, _)| a);

        let (_, kind, ksz, vsz, entries, existed, _) = specs[victim];
        let mut progressed = false;

        // #82(d): first try building across ALL gaps at once. This succeeds
        // when the free sectors suffice IN TOTAL, covering the case a
        // per-gap attempt cannot: a tree larger than every individual gap.
        // Only space strictly below the victim's top can improve on it.
        let below: Vec<(u64, u64)> = gaps.iter().copied()
            .filter(|&(gs, _)| gs < victim_top)
            .map(|(gs, ge)| (gs, ge.min(victim_top)))
            .filter(|&(gs, ge)| ge > gs)
            .collect();
        if !below.is_empty() {
            if let Ok((root, frontier)) = build_one_gaps(io, ctxp, &below, cur_bump,
                existed, kind, ksz, vsz, entries)
            {
                let bump = if frontier > cur_bump { frontier } else { cur_bump };
                let mut b = Built { inode: ir, pack: pr, free: fr, quota: qr,
                                    dead: dr, bump };
                // Every arm explicit: the old `_ => quota` catch-all would
                // silently absorb the new index and write a dead-extent root
                // into quota_tree_root — the exact #115 failure, self-inflicted.
                match victim { 0 => b.inode = root, 1 => b.pack = root,
                               2 => b.free = root, 3 => b.quota = root,
                               4 => b.dead = root,
                               _ => unreachable!("victim index out of range") }
                commit(v, io, &b, next_ino, false)?;
                let span: u64 = below.iter().map(|&(a, c)| c - a).sum();
                println!("  crash-safe: moved tree kind={kind} across {} gap(s) \
({span} free sectors), top was {victim_top}", below.len());
                moved += 1;
                continue;
            }
        }

        for &(gs, ge) in &gaps {
            if gs >= victim_top { break; }          // cannot improve from here
            let Ok((root, frontier)) = build_one(io, ctxp, gs, ge, existed, kind, ksz, vsz, entries)
                else { continue };
            if frontier == 0 || frontier - 1 >= victim_top { continue; }  // not strictly lower
            let bump = if frontier > cur_bump { frontier } else { cur_bump };
            let mut b = Built { inode: ir, pack: pr, free: fr, quota: qr,
                                dead: dr, bump };
            match victim { 0 => b.inode = root, 1 => b.pack = root,
                           2 => b.free = root, 3 => b.quota = root,
                           4 => b.dead = root,
                           _ => unreachable!("victim index out of range") }
            commit(v, io, &b, next_ino, false)?;
            println!("  crash-safe: moved tree kind={kind} to [{gs},{frontier}) \
(top {victim_top} -> {})", frontier - 1);
            moved += 1;
            progressed = true;
            break;
        }
        if !progressed { break; }
    }

    // Reclaim: the bump may now sit far above the highest live node. Lower it
    // exactly once, at the end — never during the loop, because a bump below a
    // live node is precisely the corruption build_all's aliasing note warns of.
    if moved > 0 {
        // SAFETY: `v` is an open volume handle.
        let (ir, pr, fr, qr, dr) = unsafe {(
            tessera_volume_inode_root(v), tessera_volume_pack_registry_root(v),
            tessera_volume_free_extent_root(v), tessera_volume_quota_tree_root(v),
            tessera_volume_dead_extent_root(v),
        )};
        // ★ Every reserve tree, from tessera/reserve_trees.h. Omitting ONE
        // here is what let the bump drop below live dead-extent nodes and
        // corrupt the volume; a generated sweep cannot be short a tree.
        let mut all: Vec<u64> = Vec::new();
        for t in RESERVE_TREES {
            // SAFETY: `v` is an open volume handle and `t` is from `RESERVE_TREES`.
            let r = unsafe { reserve_tree_root(v, t) };
            live_nodes(io, r, t.kind, t.ksz, t.vsz, &mut all)?;
        }
        let top = all.iter().copied().max().map(|m| m + 1).unwrap_or(mr_start);
        let b = Built { inode: ir, pack: pr, free: fr, quota: qr, dead: dr,
                        bump: top.max(mr_start) };
        commit(v, &io, &b, next_ino, true)?;
        println!("  crash-safe: bounded staging done — bump lowered to {}", b.bump);
    }
    Ok(moved)
}

fn run(path: &str, apply: bool, force: bool, stage_cap: Option<u64>) -> Result<i32, String> {
    let f = if apply {
        open_file_rw(path).map_err(|e| format!("open {path} (rw): {e}"))?
    } else {
        open_file_ro(path).map_err(|e| format!("open {path}: {e}"))?
    };
    let mut ctx = DiskCtx::ro(fd_of(&f));
    let io = make_io(&mut ctx);
    // Access ctx ONLY through this raw pointer past here (see build_all): io's
    // alloc callback aliases ctx, so a &mut binding across the FFI build is UB.
    // Derive it FROM io.ctx (the same pointer/provenance the callbacks use) —
    // NOT a second `&mut ctx` reborrow, which would push a fresh tag above io's
    // and let (*ctxp).bump_max writes invalidate io's pointer (UB under Miri
    // Stacked + Tree Borrows, even though it dodges the LLVM `noalias` miscompile).
    let ctxp = io.ctx as *mut DiskCtx;

    let mut v: *mut tessera_volume_t = std::ptr::null_mut();
    // SAFETY: `io` points to live `ctx` and `&mut v` is a valid out-pointer.
    if unsafe { tessera_volume_open(&io, &mut v) } != 0 {
        return Err("SUPERBLOCK INVALID (tessera_volume_open failed)".into());
    }

    // SAFETY: `v` is an open volume handle.
    let inode_root  = unsafe { tessera_volume_inode_root(v) };
    // SAFETY: `v` is an open volume handle.
    let pack_root   = unsafe { tessera_volume_pack_registry_root(v) };
    // SAFETY: `v` is an open volume handle.
    let free_root   = unsafe { tessera_volume_free_extent_root(v) };
    // SAFETY: `v` is an open volume handle.
    let quota_root  = unsafe { tessera_volume_quota_tree_root(v) };
    // SAFETY: `v` is an open volume handle.
    let dead_root   = unsafe { tessera_volume_dead_extent_root(v) };
    // SAFETY: `v` is an open volume handle.
    let snap_root   = unsafe { tessera_volume_snapshots_root(v) };
    // SAFETY: `v` is an open volume handle.
    let next_ino    = unsafe { tessera_volume_next_inode_no(v) };
    // SAFETY: `v` is an open volume handle.
    let generation  = unsafe { tessera_volume_generation(v) };
    // SAFETY: `v` is an open volume handle.
    let mr_start    = unsafe { tessera_volume_meta_reserve_start(v) };
    // SAFETY: `v` is an open volume handle.
    let mr_len      = unsafe { tessera_volume_meta_reserve_length(v) };
    // SAFETY: `v` is an open volume handle.
    let mr_bump     = unsafe { tessera_volume_meta_reserve_bump(v) };
    let used = mr_bump - mr_start;

    println!("tessera-repack: {path}");
    println!("  generation:    {generation}");
    println!("  meta reserve:  bump {used} / {mr_len} sectors ({:.1}% of ceiling)",
        100.0 * used as f64 / mr_len as f64);
    println!("  snapshots:     {}", if snap_root == 0 { "none".into() } else { format!("root@{snap_root} (will be RETIRED)") });

    if !apply {
        let pct = 100.0 * used as f64 / mr_len as f64;
        if pct < 50.0 {
            println!("  reserve is healthy ({pct:.1}% of ceiling) — repack likely UNNECESSARY.");
            println!("  (repack helps only when the bump is stuck high; on a healthy volume it");
            println!("   drops snapshots for no reserve gain.)");
        } else {
            println!("  reserve is HIGH ({pct:.1}% of ceiling) — repack recommended.");
        }
        println!("  re-run with -y/--apply to compact — retires snapshots, rewrites the 4 live");
        println!("  trees crash-safely (staged into unreferenced reserve sectors), lowers the bump.");
        // SAFETY: `v` is an open volume handle consumed by close.
        unsafe { tessera_volume_close(v) };
        return Ok(0);
    }

    // Read every entry of the four live trees into RAM, and collect the live
    // node-set (which reserve sectors the current committed SB references) —
    // both BEFORE writing anything, since the rewrite reuses reserve sectors.
    let trees = Trees {
        inodes: read_tree(&io, inode_root, TESSERA_BTREE_KIND_INODE,   4,  TESSERA_INODE_RECORD_SIZE)?,
        packs:  read_tree(&io, pack_root,  TESSERA_BTREE_KIND_PACK_REG, 16, TESSERA_REGISTRY_ENTRY_SIZE)?,
        frees:  read_tree(&io, free_root,  TESSERA_BTREE_KIND_FREE_EXT, 8,  8)?,
        quotas: read_tree(&io, quota_root, TESSERA_BTREE_KIND_QUOTA,    8,  128)?,
        deads:  read_tree(&io, dead_root,  TESSERA_BTREE_KIND_DEAD_EXT, 8,  24)?,
        existed: (inode_root != 0, pack_root != 0, free_root != 0, quota_root != 0,
                  dead_root != 0),
    };
    println!("  read: {} inodes, {} packs, {} free-extents, {} quota domains, \
{} dead extents",
        trees.inodes.len(), trees.packs.len(), trees.frees.len(), trees.quotas.len(),
        trees.deads.len());

    // --stage-cap artificially shrinks the usable reserve so the all-at-once
    // path FAILS on demand. Without it the Phase-A refusal only appears on a
    // large, heavily-used, fragmented reserve (the dev root reached it at
    // 408,544 sectors); synthetic volumes always fit, which left the recovery
    // path untestable — and an untestable recovery path is how #57 happened.
    let ceiling = match stage_cap {
        Some(n) => (mr_start + n).min(mr_start + mr_len),
        None    => mr_start + mr_len,
    };
    if stage_cap.is_some() {
        println!("  --stage-cap: usable reserve clamped to [{mr_start},{ceiling}) for testing");
    }

    if force {
        // Legacy in-place overwrite — NOT crash-safe. Only if explicitly asked.
        println!("  --force: in-place overwrite from reserve start (NOT crash-safe — back up first)");
        let b = build_all(&io, ctxp, mr_start, ceiling, &trees)?;
        commit(v, &io, &b, next_ino, true)?;
        rebuild_index_after_repack(&f, &io, ctxp, v, path);
        report_done(v, mr_start, used, b.bump, path, trees.packs.len());
        return Ok(0);
    }

    // Crash-safe staged compaction. Each pass recomputes the live node-set from
    // the CURRENT committed roots (they move after every commit):
    //   - Phase B: if the compacted trees fit in the free prefix below the
    //     lowest live node, build them there and commit exact — bump reclaimed,
    //     done in one atomic step. A build that overruns the prefix touches only
    //     free sectors and does NOT commit, so it falls through harmlessly.
    //   - Phase A: otherwise stage into the free headroom above the bump and
    //     commit (snapshots retired, roots repointed at the staged copy). Now the
    //     whole low region is unreferenced, so the next pass takes Phase B and
    //     compacts to the reserve start.
    // Converges in at most two commits (Phase A then Phase B); 3 passes is slack.
    for _ in 0..3 {
        // The roots themselves are read per-tree by the sweep below; only the
        // bump is needed here. commit() updates v, so this is the CURRENT one.
        // SAFETY: `v` is an open volume handle.
        let cur_bump = unsafe { tessera_volume_meta_reserve_bump(v) };
        // Same generated sweep as the reclaim step: every reserve tree.
        let mut live: Vec<u64> = Vec::new();
        for t in RESERVE_TREES {
            // SAFETY: `v` is an open volume handle and `t` is from `RESERVE_TREES`.
            let r = unsafe { reserve_tree_root(v, t) };
            live_nodes(&io, r, t.kind, t.ksz, t.vsz, &mut live)?;
        }
        let first_live = live.iter().copied().min().unwrap_or(ceiling);

        // Phase B: fit entirely below the lowest live node?
        if first_live > mr_start {
            if let Ok(b) = build_all(&io, ctxp, mr_start, first_live, &trees) {
                commit(v, &io, &b, next_ino, true)?;
                println!("  crash-safe: compacted into the free reserve prefix (commit, bump lowered)");
                rebuild_index_after_repack(&f, &io, ctxp, v, path);
                report_done(v, mr_start, used, b.bump, path, trees.packs.len());
                return Ok(0);
            }
        }

        // Phase A: stage into headroom above the current bump, commit, loop.
        let headroom = ceiling.saturating_sub(cur_bump);
        let need = live.len() as u64;
        let a = match build_all(&io, ctxp, cur_bump, ceiling, &trees) {
            Ok(a) => a,
            Err(_) => {
                // All-at-once needs sum(trees) of contiguous space. Fall back
                // to moving ONE tree at a time (#82): peak requirement becomes
                // the largest single tree, and any free gap qualifies.
                println!("  all-at-once staging does not fit ({need} live sectors, \
{headroom} contiguous above the bump) — trying bounded per-tree staging");
                let moved = stage_bounded(v, &io, ctxp, mr_start, ceiling, &trees, next_ino)?;
                if moved > 0 {
                    println!("  bounded staging moved {moved} tree(s); re-evaluating");
                    continue;   // outer loop retries Phase B / A with more room
                }
                let all_gaps = free_gaps(&live, mr_start, ceiling);
                let total_free: u64 = all_gaps.iter().map(|&(a, b)| b - a).sum();
                let ngaps = all_gaps.len();
                return Err(format!(
                    "insufficient reserve to repack crash-safely.\n  \
all-at-once staging needs {need} CONTIGUOUS free sector(s); only {headroom} \
are free above the bump.\n  per-tree staging (#82d) needs only the LARGEST \
single tree to fit in the {total_free} sector(s) free across {ngaps} gap(s), \
which it also could not do — no tree could be placed lower than it already \
sits.\n  Grow the meta-reserve by at least {} sector(s) ({} MiB) and re-run; \
or re-run with --force for an in-place (NOT crash-safe) compaction — back up \
first.",
                    need.saturating_sub(headroom).max(1),
                    (need.saturating_sub(headroom).max(1) * 4096).div_ceil(1024 * 1024)));
            }
        };
        commit(v, &io, &a, next_ino, false)?;   // grow-only bump; snapshots now retired
        println!("  crash-safe: staged compacted trees in reserve headroom (snapshots retired)");
    }
    Err("repack did not converge in 3 passes (unexpected)".into())
}

/// Rebuild the blob->pack index that this repack necessarily dropped (#75).
///
/// repack rewrites the meta-reserve, so the old index would point at reused
/// sectors and MUST be dropped — but leaving it absent is a trap: the window
/// between "repack finished" and "operator runs tessera-reindex" is exactly
/// when a reboot becomes a multi-minute apparent hang, because every cold
/// read then scans the whole pack registry.
///
/// Done as a SEPARATE commit after the compaction commits, deliberately. The
/// tree is built in fresh reserve sectors nothing references yet, so if this
/// step fails or is interrupted the volume simply keeps blob_index_root = 0 —
/// exactly the state repack produced before this change, and one that
/// tessera-debug and tessera-fsck now both report explicitly. So the worst
/// case is the old behaviour, never a worse one.
fn rebuild_index_after_repack(f: &std::fs::File, io: &tessera_block_io_t,
    ctxp: *mut DiskCtx, v: *mut tessera_volume_t, path: &str)
{
    // SAFETY: `v` is an open volume handle.
    let pack_root = unsafe { tessera_volume_pack_registry_root(v) };
    // SAFETY: `v` is an open volume handle.
    let bump0 = unsafe { tessera_volume_meta_reserve_bump(v) };
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    unsafe { (*ctxp).bump.set(bump0); }
    // SAFETY: `ctxp` is derived from `io.ctx` with no live `&mut DiskCtx` alias.
    match unsafe { rebuild_blob_index(f, io, ctxp, pack_root) } {
        Ok((root, nblobs, npacks, new_bump)) => {
            let commit = tessera_commit_roots_t {
                // SAFETY: `v` is an open volume handle.
                inode_root:         unsafe { tessera_volume_inode_root(v) },
                pack_registry_root: pack_root,
                // SAFETY: `v` is an open volume handle.
                free_extent_root:   unsafe { tessera_volume_free_extent_root(v) },
                // SAFETY: `v` is an open volume handle.
                quota_tree_root:    unsafe { tessera_volume_quota_tree_root(v) },
                // SAFETY: `v` is an open volume handle.
                snapshots_root:     unsafe { tessera_volume_snapshots_root(v) },
                meta_reserve_bump:  new_bump,
                // SAFETY: `v` is an open volume handle.
                next_inode_no:      unsafe { tessera_volume_next_inode_no(v) },
                blob_index_root:    root,
                // Ignored: TESSERA_COMMIT_DEAD_EXTENT is not set, so the
                // superblock's own dead_extent_root is preserved.
                dead_extent_root:   0,
            };
            // SAFETY: `v` is an open volume handle and `&commit` is valid.
            let rc = unsafe { tessera_volume_commit_roots(v, &commit) };
            if rc == 0 {
                println!("  blob index REBUILT: root@{root}, {nblobs} blobs from \
{npacks} packs, {} reserve sectors", new_bump.saturating_sub(bump0));
            } else {
                println!("tessera-repack: index rebuild commit failed (rc={rc}) — \
volume is fine, but run `tessera-reindex {path}` before mounting.");
            }
        }
        Err(e) => {
            println!("tessera-repack: could not rebuild the blob index ({e}) — \
volume is fine, but run `tessera-reindex {path}` before mounting.");
        }
    }
}

fn report_done(v: *mut tessera_volume_t, mr_start: u64, used: u64, new_bump: u64,
    path: &str, npacks: usize) {
    // SAFETY: `v` is an open volume handle consumed by close.
    unsafe { tessera_volume_close(v) };
    let new_used = new_bump - mr_start;
    println!("  compacted:     bump {used} -> {new_used} sectors  (reclaimed {} sectors headroom)",
        used.saturating_sub(new_used));
    /*
     * The blob->pack index was dropped (commit() sets blob_index_root = 0,
     * correctly: the reserve is rewritten under it, and a STALE index returns
     * wrong data while no index is merely slow). But saying so only in a
     * source comment is a trap — without the index every cold read linearly
     * scans the pack registry, and the next boot sits at "Loading kernel..."
     * with the CPU pegged and NO console output for many minutes, which is
     * indistinguishable from a hang. That happened here on a 63929-pack dev
     * root: ~20 minutes to boot, versus 8 seconds for tessera-reindex to
     * rebuild the index. Say it loudly, and scale the wording to the cost.
     */
    println!("tessera-repack: DONE — run tessera-fsck to verify.");
    let _ = npacks;
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RepackCli {
    path: Option<String>,
    apply: bool,
    force: bool,
    stage_cap: Option<u64>,
    background: bool,
}

fn parse_cli<I: IntoIterator<Item = String>>(args: I) -> RepackCli {
    let mut cli = RepackCli::default();
    for a in args.into_iter().skip(1) {
        match a.as_str() {
            "-y" | "--apply" => cli.apply = true,
            "--force" => {
                cli.apply = true;
                cli.force = true;
            }
            "--background" | "--defer-game-mode" => cli.background = true,
            s if s.starts_with("--stage-cap=") => {
                cli.stage_cap = s["--stage-cap=".len()..].parse::<u64>().ok();
                cli.apply = true;
            }
            s if !s.starts_with('-') => cli.path = Some(s.to_string()),
            _ => {}
        }
    }
    cli
}

fn main() -> ExitCode {
    let cli = parse_cli(std::env::args());
    let path = match cli.path {
        Some(p) => p,
        None => {
            eprintln!("usage: tessera-repack [-y|--apply] [--force] [--background|--defer-game-mode] PATH");
            eprintln!("  offline meta-reserve compaction (volume must be UNMOUNTED)");
            eprintln!("  default: report reserve state");
            eprintln!("  -y:      crash-safe compact — retire snapshots, stage into unreferenced");
            eprintln!("           reserve sectors, lower the bump");
            eprintln!("  --force: in-place overwrite (NOT crash-safe) when the reserve is too");
            eprintln!("           maxed for the staged path — back up first");
            eprintln!("  --background, --defer-game-mode:");
            eprintln!("           defer cleanly before touching any volume while Game Mode is active");
            eprintln!("  --stage-cap=N: TESTING — clamp the usable reserve to N sectors so the");
            eprintln!("           all-at-once path fails and the bounded per-tree path is taken");
            return ExitCode::from(2);
        }
    };
    if defer_if_background("tessera-repack", cli.background) {
        return ExitCode::SUCCESS;
    }
    match run(&path, cli.apply, cli.force, cli.stage_cap) {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => { eprintln!("tessera-repack: {e}"); ExitCode::from(1) }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_cli;

    #[test]
    fn cli_parses_background_and_alias_without_affecting_default() {
        let def = parse_cli(["tessera-repack", "/dev/md0"].into_iter().map(String::from));
        assert!(!def.background);
        assert_eq!(def.path.as_deref(), Some("/dev/md0"));

        let bg = parse_cli(
            ["tessera-repack", "--background", "-y", "/dev/md0"]
                .into_iter()
                .map(String::from),
        );
        assert!(bg.background);
        assert!(bg.apply);

        let alias = parse_cli(
            ["tessera-repack", "--defer-game-mode", "/dev/md0"]
                .into_iter()
                .map(String::from),
        );
        assert!(alias.background);
    }
}
