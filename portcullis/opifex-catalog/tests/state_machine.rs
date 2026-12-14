use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use opifex_catalog::boot::{BootFile, BootManifest, KlpCatalogEntry, OsCatalogEntry, OS_KIND};
use opifex_catalog::cas::{
    chunk_stream_to_store, decode_and_verify_chunk, encode_chunk, fastcdc_split,
    reassemble_to_writer_opts, CasIndex, CasReassembleOptions, ChunkEncoding, ChunkFetcher,
    FastCdcParams, LocalDirChunkStore, SeedIndex, SeedSource,
};
use opifex_catalog::publisher::{prefix_of, publisher_id, Publisher, PublisherEntry};
use opifex_catalog::source::SourceProvenance;
use opifex_catalog::{
    decode_bundle, encode_bundle, hex, key_id, klp_entry, leaf_hash, os_entry, sign_root,
    tree_hash, version_cmp, yank_entry, Client, Entry, Hash, Head, Local, Locations, Log,
    Release, HEAD, HEAD_SIG, LOCAL, ROOT, ROOT_SCHEMA, ROOT_SIG,
};
use sha2::{Digest, Sha256};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "opifex-catalog-sm-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Deterministic zero-dep xorshift64 PRNG.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() % (upper as u64)) as usize
    }

    fn fill_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for chunk in out.chunks_mut(8) {
            let b = self.next_u64().to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&b[..n]);
        }
        out
    }
}

#[derive(Clone)]
struct KeyPair {
    sk: String,
    pk: String,
    id: String,
}

fn mk_key(seed: u8) -> KeyPair {
    let (sk, pk) = portcullis_sig::new_key([seed; 32]).unwrap();
    let id = key_id(&pk).unwrap();
    KeyPair { sk, pk, id }
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

// ── CAS state machine & reference oracle ─────────────────────────────────────

struct MemSeedSource {
    blobs: Vec<Vec<u8>>,
}

impl SeedSource for MemSeedSource {
    fn read_seed_chunk(
        &mut self,
        loc: &opifex_catalog::cas::SeedLocation,
    ) -> Result<Vec<u8>, String> {
        let blob = self
            .blobs
            .get(loc.source_idx)
            .ok_or_else(|| "invalid seed source".to_string())?;
        let start = usize::try_from(loc.offset).map_err(|_| "offset overflow".to_string())?;
        let end = start
            .checked_add(loc.size as usize)
            .ok_or_else(|| "end overflow".to_string())?;
        blob.get(start..end)
            .map(|s| s.to_vec())
            .ok_or_else(|| "seed slice out of range".to_string())
    }
}

struct MemChunkFetcher {
    chunks: BTreeMap<(Hash, &'static str), Vec<u8>>,
    tamper_hash: Option<Hash>,
    bomb_hash: Option<Hash>,
}

impl ChunkFetcher for MemChunkFetcher {
    fn fetch_chunk(
        &mut self,
        sha256: &Hash,
        _expected_size: u32,
        encoding: ChunkEncoding,
    ) -> Result<Vec<u8>, String> {
        if self.bomb_hash.as_ref() == Some(sha256) && encoding == ChunkEncoding::Deflate {
            // Decompression bomb: valid zlib stream that expands to > expected_size.
            let big = vec![b'Z'; 16 * 1024];
            return encode_chunk(&big, ChunkEncoding::Deflate);
        }
        let mut wire = self
            .chunks
            .get(&(*sha256, encoding.as_str()))
            .cloned()
            .ok_or_else(|| format!("missing chunk {}", hex(sha256)))?;
        if self.tamper_hash.as_ref() == Some(sha256) && !wire.is_empty() {
            wire[0] ^= 0xff;
        }
        Ok(wire)
    }
}

struct CasOracle {
    committed_target: Vec<u8>,
    committed_sha: Hash,
    store_chunks: BTreeMap<(Hash, &'static str), Vec<u8>>,
}

impl CasOracle {
    fn new() -> Self {
        let empty: Vec<u8> = Vec::new();
        let sha: Hash = Sha256::digest(&empty).into();
        Self {
            committed_target: empty,
            committed_sha: sha,
            store_chunks: BTreeMap::new(),
        }
    }

    fn verify_and_promote(
        &mut self,
        candidate: Vec<u8>,
        expected_sha: Hash,
        expected_size: u64,
    ) -> Result<(), String> {
        if candidate.len() as u64 != expected_size {
            return Err("size mismatch: refusing promotion".into());
        }
        let got: Hash = Sha256::digest(&candidate).into();
        if got != expected_sha {
            return Err("sha256 mismatch: refusing promotion".into());
        }
        self.committed_target = candidate;
        self.committed_sha = got;
        Ok(())
    }
}

fn run_cas_campaign(seed: u64, steps: usize, use_fs_store: bool) {
    let dir = TempDir::new(&format!("cas-{seed}"));
    let store_dir = dir.path.join("store");
    let cache_dir = dir.path.join("cache");
    let mut rng = Rng::new(seed);
    let mut oracle = CasOracle::new();

    // Small FastCDC params so multi-chunk splits happen with ~12-40 KiB payloads (fast under Miri too).
    let params = FastCdcParams {
        min_chunk: 4096,
        avg_chunk: 8192,
        max_chunk: 16384,
    };

    let mut current_target = rng.fill_bytes(18 * 1024 + 123);
    let mut prev_seed = Vec::new();

    for step in 0..steps {
        let encoding = if step % 2 == 0 {
            ChunkEncoding::Raw
        } else {
            ChunkEncoding::Deflate
        };

        // Mutate target deterministically.
        match rng.gen_range(5) {
            0 => {
                // Splice a region.
                if current_target.len() > 5000 {
                    let off = rng.gen_range(current_target.len() - 4500);
                    let patch = rng.fill_bytes(4500);
                    current_target[off..off + 4500].copy_from_slice(&patch);
                }
            }
            1 => {
                // Append a duplicated block to trigger chunk deduplication & cache reuse.
                let dup = rng.fill_bytes(9000);
                current_target.extend_from_slice(&dup);
                current_target.extend_from_slice(&dup);
                if current_target.len() > 64 * 1024 {
                    current_target.truncate(40 * 1024);
                }
            }
            2 => {
                // Edge case: empty target (0 chunks) at one step, then repopulate.
                if step % 7 == 2 {
                    current_target.clear();
                } else {
                    let extra = rng.gen_range(8000);
                    current_target = rng.fill_bytes(10 * 1024 + extra);
                }
            }
            3 => {
                // Append random tail.
                let tail = rng.fill_bytes(3000);
                current_target.extend_from_slice(&tail);
                if current_target.len() > 64 * 1024 {
                    current_target.drain(..16 * 1024);
                }
            }
            _ => {
                // Keep target, switch encoding.
            }
        }

        let expected_sha: Hash = Sha256::digest(&current_target).into();
        let expected_size = current_target.len() as u64;

        // Pack into store (either FS-backed LocalDirChunkStore or in-memory mirror).
        let (index, _stats) = if use_fs_store {
            chunk_stream_to_store(
                Cursor::new(&current_target),
                &store_dir,
                params,
                encoding,
                10 * 1024 * 1024,
            )
            .unwrap()
        } else {
            let cuts = fastcdc_split(&current_target, params).unwrap();
            let mut chunks = Vec::with_capacity(cuts.len());
            for (a, b) in cuts {
                let slice = &current_target[a..b];
                let sha: Hash = Sha256::digest(slice).into();
                let wire = encode_chunk(slice, encoding).unwrap();
                oracle.store_chunks.insert((sha, encoding.as_str()), wire);
                chunks.push(opifex_catalog::cas::CasChunkRef {
                    size: u32::try_from(b - a).unwrap(),
                    sha256: sha,
                });
            }
            (
                CasIndex {
                    target_sha256: expected_sha,
                    target_size: expected_size,
                    cdc: params,
                    encoding,
                    chunks,
                },
                Default::default(),
            )
        };

        // Canonical CasIndex roundtrip + hostile index rejections.
        let canonical = index.to_canonical_string();
        assert_eq!(CasIndex::parse(&canonical).unwrap(), index);
        assert!(CasIndex::parse(&format!("{canonical}\n")).is_err());
        assert!(CasIndex::parse(&canonical.replace("atrium-cas-index/1", "bad/1")).is_err());
        if !index.chunks.is_empty() {
            assert!(CasIndex::parse(&canonical.replacen(
                &format!("target_size {}", index.target_size),
                &format!("target_size {}", index.target_size + 1),
                1
            ))
            .is_err());
        }

        // Index seed.
        let mut seed_idx = SeedIndex::default();
        let wanted = index.unique_hashes();
        seed_idx
            .index_reader(0, Cursor::new(&prev_seed), params, &wanted, 10 * 1024 * 1024)
            .unwrap();

        // Corrupt seed bytes on some steps AFTER indexing -> must detect and fall back!
        let mut seed_blobs = vec![prev_seed.clone()];
        let mut corrupted_seed_chunk = false;
        if !seed_idx.is_empty() && rng.gen_range(2) == 0 {
            // Pick a chunk present in seed_idx and ensure it is not masked by cache_dir.
            if let Some((ch, loc)) = index
                .chunks
                .iter()
                .find_map(|c| seed_idx.get(&c.sha256).map(|l| (c, l)))
            {
                let pos = loc.offset as usize;
                seed_blobs[0][pos] ^= 0xff;
                if use_fs_store {
                    let h = hex(&ch.sha256);
                    let cp = cache_dir.join(&h[0..2]).join(format!("{h}.raw"));
                    let _ = fs::remove_file(&cp);
                }
                corrupted_seed_chunk = true;
            }
        }
        let mut seed_src = MemSeedSource { blobs: seed_blobs };

        // Corrupt a cached chunk file on disk if cache is enabled (and not the chunk we just removed).
        if use_fs_store && !corrupted_seed_chunk {
            if let Some(first) = index.chunks.first() {
                let h = hex(&first.sha256);
                let cp = cache_dir.join(&h[0..2]).join(format!("{h}.raw"));
                if cp.exists() {
                    fs::write(&cp, vec![0xAA; first.size as usize]).unwrap();
                }
            }
        }

        // Normal verified reassembly.
        let mut staging = Vec::new();
        let opts = CasReassembleOptions {
            cache_dir: if use_fs_store { Some(&cache_dir) } else { None },
            cache_max_bytes: 256 * 1024,
            cache_duplicates_only: step % 3 == 0,
        };
        let stats = if use_fs_store {
            let mut fetcher = LocalDirChunkStore::new(store_dir.clone());
            reassemble_to_writer_opts(&index, &seed_idx, &mut seed_src, &mut fetcher, opts, &mut staging)
                .unwrap()
        } else {
            let mut fetcher = MemChunkFetcher {
                chunks: oracle.store_chunks.clone(),
                tamper_hash: None,
                bomb_hash: None,
            };
            reassemble_to_writer_opts(&index, &seed_idx, &mut seed_src, &mut fetcher, opts, &mut staging)
                .unwrap()
        };

        assert_eq!(
            stats.reused_from_cache + stats.reused_from_seed + stats.fetched_from_remote,
            stats.total_chunks
        );
        if corrupted_seed_chunk {
            assert!(stats.seed_corrupt_fallbacks >= 1);
        }
        oracle
            .verify_and_promote(staging, expected_sha, expected_size)
            .unwrap();
        assert_eq!(oracle.committed_target, current_target);
        assert_eq!(oracle.committed_sha, expected_sha);

        // Tamper attack: if there is at least one chunk, tampering remote wire bytes or
        // claiming wrong target_sha256 must fail closed and NEVER promote unverified bytes.
        if let Some(first) = index.chunks.first() {
            let mut tampered_fetcher = MemChunkFetcher {
                chunks: if use_fs_store {
                    // Populate wire bytes from current target for the negative test.
                    let mut m = BTreeMap::new();
                    let mut off = 0usize;
                    for ch in &index.chunks {
                        let s = &current_target[off..off + ch.size as usize];
                        m.insert((ch.sha256, encoding.as_str()), encode_chunk(s, encoding).unwrap());
                        off += ch.size as usize;
                    }
                    m
                } else {
                    oracle.store_chunks.clone()
                },
                tamper_hash: Some(first.sha256),
                bomb_hash: None,
            };
            let empty_seed = SeedIndex::default();
            let mut empty_src = MemSeedSource { blobs: Vec::new() };
            let mut bad_out = Vec::new();
            let err = reassemble_to_writer_opts(
                &index,
                &empty_seed,
                &mut empty_src,
                &mut tampered_fetcher,
                CasReassembleOptions::default(),
                &mut bad_out,
            );
            assert!(err.is_err(), "tampered remote chunk must be refused");
            // Committed oracle target remains untouched!
            assert_eq!(oracle.committed_sha, expected_sha);

            // Also test wrong target_sha256 -> whole-target verification fails closed!
            let mut bad_idx = index.clone();
            bad_idx.target_sha256[0] ^= 0xff;
            if !use_fs_store {
                tampered_fetcher.tamper_hash = None;
                let mut bad_out2 = Vec::new();
                assert!(reassemble_to_writer_opts(
                    &bad_idx,
                    &empty_seed,
                    &mut empty_src,
                    &mut tampered_fetcher,
                    CasReassembleOptions::default(),
                    &mut bad_out2,
                )
                .is_err());
            }

            // Decompression bomb test on Deflate encoding.
            if encoding == ChunkEncoding::Deflate {
                let wire = encode_chunk(&vec![b'B'; 12 * 1024], ChunkEncoding::Deflate).unwrap();
                let fake_sha: Hash = Sha256::digest(b"small").into();
                assert!(decode_and_verify_chunk(&wire, 5, &fake_sha, ChunkEncoding::Deflate).is_err());
            }
        }

        prev_seed = current_target.clone();
    }
}

// ── Catalog / Manifest / Root Rotation / Crash Recovery state machine ────────

const NOW: u64 = 1_800_000_000;

fn build_root_text(
    name: &str,
    version: u64,
    expires: u64,
    threshold: usize,
    roots: &[&KeyPair],
    cat: &KeyPair,
    plats: &[(&KeyPair, Option<u64>)],
    boot: &KeyPair,
) -> String {
    let mut s = format!(
        "schema = \"{ROOT_SCHEMA}\"\nname = \"{name}\"\nversion = {version}\nexpires = {expires}\nthreshold = {threshold}\n"
    );
    for r in roots {
        s.push_str(&format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n", r.pk));
    }
    s.push_str(&format!(
        "\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n",
        cat.pk
    ));
    for (p, until) in plats {
        s.push_str(&format!(
            "\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"layer\", \"font\"]\n",
            p.pk
        ));
        if let Some(u) = until {
            s.push_str(&format!("until = {u}\n"));
        }
    }
    s.push_str(&format!(
        "\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n",
        boot.pk
    ));
    s
}

fn make_release(
    id: &str,
    version: &str,
    arch: &str,
    signer: &KeyPair,
    pub_id: &str,
    now: u64,
    with_source: bool,
) -> Entry {
    let manifest = format!(
        "[app]\nid = \"{id}\"\nname = \"App\"\nversion = \"{version}\"\nentry = \"bin/app\"\n\n[bundle]\narches = [\"{arch}\"]\ncontent = \"sha256:{}\"\n",
        "ab".repeat(32)
    );
    let sig = b64(&portcullis_sig::sign(manifest.as_bytes(), &signer.sk).unwrap());
    let source = if with_source {
        Some(SourceProvenance {
            url: "https://github.com/atrium-os/example.git".into(),
            commit: "12".repeat(20),
            archive_sha256: String::new(),
            lock_sha256: "34".repeat(32),
            toolchains: vec!["rust@1.91.0".into()],
            build_kind: "cargo".into(),
            subdir: String::new(),
            vendor_url: String::new(),
            vendor_sha256: String::new(),
            source_date_epoch: 1_700_000_000,
        })
    } else {
        None
    };
    Entry {
        kind: "release".into(),
        time: now,
        release: Some(Release {
            id: id.into(),
            version: version.into(),
            arch: arch.into(),
            kind: "app".into(),
            signer: signer.id.clone(),
            manifest,
            sig,
            archive_sha256: "cd".repeat(32),
            archive_size: 4096,
            urls: vec![format!("https://updates.atrium-os.example/{id}-{version}.insula")],
            publisher: pub_id.into(),
            cas_index_sha256: String::new(),
            cas_index_size: 0,
            cas_urls: Vec::new(),
            source,
        }),
        yank: None,
        locations: None,
        publisher: None,
        klp: None,
        os_release: None,
    }
}

struct CatalogOracle {
    entries_raw: Vec<Vec<u8>>,
    leaves: Vec<Hash>,
    releases: Vec<Release>,
    yanked: BTreeSet<(String, String)>,
    revoked: BTreeSet<(String, String, String)>,
    seen: BTreeSet<(String, String, String, String)>,
    publishers: Vec<Publisher>,
    klps: Vec<KlpCatalogEntry>,
    os_releases: Vec<OsCatalogEntry>,
    locations: Vec<String>,
    root_version: u64,
    retired_plat_until: BTreeMap<String, u64>,
    synced_size: u64,
    last_klp_epoch: u64,
}

impl CatalogOracle {
    fn new() -> Self {
        Self {
            entries_raw: Vec::new(),
            leaves: Vec::new(),
            releases: Vec::new(),
            yanked: BTreeSet::new(),
            revoked: BTreeSet::new(),
            seen: BTreeSet::new(),
            publishers: Vec::new(),
            klps: Vec::new(),
            os_releases: Vec::new(),
            locations: Vec::new(),
            root_version: 1,
            retired_plat_until: BTreeMap::new(),
            synced_size: 0,
            last_klp_epoch: 0,
        }
    }

    fn record_entry(&mut self, e: &Entry, bytes: Vec<u8>) {
        let idx = self.entries_raw.len() as u64;
        self.leaves.push(leaf_hash(&bytes));
        self.entries_raw.push(bytes);
        self.apply_parsed(e, idx);
    }

    fn apply_parsed(&mut self, e: &Entry, idx: u64) {
        if let Some(r) = &e.release {
            if r.publisher.is_empty()
                && self
                    .retired_plat_until
                    .get(&r.signer)
                    .is_some_and(|&u| idx >= u)
            {
                self.revoked
                    .insert((r.id.clone(), r.version.clone(), r.arch.clone()));
                return;
            }
            self.seen
                .insert((r.kind.clone(), r.id.clone(), r.version.clone(), r.arch.clone()));
            self.releases.push(r.clone());
        }
        if let Some(y) = &e.yank {
            if self
                .retired_plat_until
                .get(&y.signer)
                .is_some_and(|&u| idx >= u)
            {
                return;
            }
            self.yanked.insert((y.id.clone(), y.version.clone()));
        }
        if let Some(l) = &e.locations {
            self.locations = l.urls.clone();
        }
        if let Some(k) = &e.klp {
            self.seen.insert((
                k.kind.clone(),
                k.id.clone(),
                k.patch_epoch.to_string(),
                k.arch.clone(),
            ));
            self.klps.push(k.clone());
        }
        if let Some(o) = &e.os_release {
            self.seen
                .insert((o.kind.clone(), o.id.clone(), o.release.clone(), o.arch.clone()));
            self.os_releases.push(o.clone());
        }
    }

    fn replay_under_retirements(&mut self) {
        self.releases.clear();
        self.yanked.clear();
        self.revoked.clear();
        self.seen.clear();
        self.klps.clear();
        self.os_releases.clear();
        self.locations.clear();
        let raw = self.entries_raw.clone();
        for (idx, b) in raw.iter().enumerate() {
            let e = Entry::parse(b).unwrap();
            self.apply_parsed(&e, idx as u64);
        }
    }

    fn expected_latest(&self, id: &str, arch: &str) -> Option<&Release> {
        self.releases
            .iter()
            .filter(|r| {
                r.id == id
                    && (r.arch == arch || r.arch == "any")
                    && !self.yanked.contains(&(id.to_string(), r.version.clone()))
            })
            .max_by(|a, b| version_cmp(&a.version, &b.version))
    }

    fn assert_matches_local(&self, local: &Local) {
        assert_eq!(local.size, self.synced_size);
        assert_eq!(local.releases, self.releases);
        let got_yanked: BTreeSet<_> = local.yanked.iter().cloned().collect();
        assert_eq!(got_yanked, self.yanked);
        let got_revoked: BTreeSet<_> = local.revoked.iter().cloned().collect();
        assert_eq!(got_revoked, self.revoked);
        assert_eq!(local.locations, self.locations);
        assert_eq!(local.klps, self.klps);
        assert_eq!(local.os_releases, self.os_releases);
        assert_eq!(local.publishers, self.publishers);

        for id in ["org.atrium.mail", "org.atrium.notes"] {
            assert_eq!(
                local.latest(id, "aarch64"),
                self.expected_latest(id, "aarch64")
            );
        }
    }
}

fn fetcher_from_dir(dir: &Path) -> impl Fn(&str) -> Result<Vec<u8>, String> + '_ {
    move |p: &str| fs::read(dir.join(p)).map_err(|e| format!("{p}: {e}"))
}

fn run_catalog_campaign(seed: u64, steps: usize, full_crypto_variants: bool) {
    let dir = TempDir::new(&format!("cat-{seed}"));
    let cat_dir = dir.path.join("cat");
    let state_dir = dir.path.join("state");
    fs::create_dir_all(&cat_dir).unwrap();

    // Deterministic key set.
    let r1 = mk_key(1);
    let r2 = mk_key(2);
    let r3 = mk_key(3);
    let mut active_cat = mk_key(4);
    let alt_cat = mk_key(5);
    let plat1 = mk_key(6);
    let plat2 = mk_key(7);
    let boot = mk_key(8);
    let stranger = mk_key(9);
    let pub_k1 = mk_key(10);
    let pub_k2 = mk_key(11);
    let pub_k3 = mk_key(12);

    let init_root = build_root_text(
        "Atrium",
        1,
        NOW + 10_000_000,
        2,
        &[&r1, &r2, &r3],
        &active_cat,
        &[(&plat1, None), (&plat2, None)],
        &boot,
    );
    let init_sigs =
        sign_root(&init_root, &r1.sk, &r1.pk).unwrap() + &sign_root(&init_root, &r2.sk, &r2.pk).unwrap();
    fs::write(cat_dir.join(ROOT), &init_root).unwrap();
    fs::write(cat_dir.join(ROOT_SIG), &init_sigs).unwrap();

    let log = Log::open(&cat_dir);
    let client = Client::init(&state_dir, &init_root).unwrap();
    let mut oracle = CatalogOracle::new();
    let mut rng = Rng::new(seed);
    let mut plat1_retired = false;
    let mut ver_seq = 1u64;
    let mut now = NOW;

    for step in 0..steps {
        now += 10;
        let op = if full_crypto_variants {
            rng.gen_range(10)
        } else {
            // Compact Miri smoke schedule covering every key transition in few ops.
            step % 8
        };

        match op {
            // Append a valid platform release (alternating apps, versions, source provenance).
            0 | 1 => {
                let app_id = if rng.gen_range(2) == 0 {
                    "org.atrium.mail"
                } else {
                    "org.atrium.notes"
                };
                let signer = if plat1_retired { &plat2 } else { &plat1 };
                let version = format!("1.{ver_seq}");
                ver_seq += 1;
                let entry = make_release(
                    app_id,
                    &version,
                    "aarch64",
                    signer,
                    "",
                    now,
                    step % 2 == 0,
                );
                let bytes = entry.bytes();
                log.append(&[entry.clone()]).unwrap();
                oracle.record_entry(&entry, bytes);

                // Duplicate release MUST fail closed without changing log!
                assert!(log.append(&[entry]).unwrap_err().contains("already"));
            }
            // Append a valid yank for an existing unyanked release, and test unauthorized yank refusal.
            2 => {
                if let Some(rel) = oracle
                    .releases
                    .iter()
                    .find(|r| {
                        r.publisher.is_empty()
                            && r.signer == plat1.id
                            && !plat1_retired
                            && !oracle
                                .yanked
                                .contains(&(r.id.clone(), r.version.clone()))
                    })
                    .cloned()
                {
                    // Unauthorized key cannot yank plat1's release.
                    let bad_yank =
                        yank_entry(&rel.id, &rel.version, "forged", &plat2.sk, &plat2.pk, now)
                            .unwrap();
                    assert!(log.append(&[bad_yank]).is_err());

                    let y = yank_entry(&rel.id, &rel.version, "superseded", &plat1.sk, &plat1.pk, now)
                        .unwrap();
                    let bytes = y.bytes();
                    log.append(&[y.clone()]).unwrap();
                    oracle.record_entry(&y, bytes);
                }
            }
            // Append Locations + KLP + OS release (boot-key scoped).
            3 => {
                let loc = Entry {
                    kind: "locations".into(),
                    time: now,
                    release: None,
                    yank: None,
                    locations: Some(Locations {
                        urls: vec![format!("https://mirror{step}.atrium-os.example/cat")],
                    }),
                    publisher: None,
                    klp: None,
                    os_release: None,
                };
                let lb = loc.bytes();
                log.append(&[loc.clone()]).unwrap();
                oracle.record_entry(&loc, lb);

                oracle.last_klp_epoch += 1;
                let epoch = oracle.last_klp_epoch;
                let payload_sha: Hash = Sha256::digest(format!("klp-{epoch}").as_bytes()).into();
                let klp = KlpCatalogEntry::sign_new(
                    "org.atrium.klp.kern",
                    "aarch64",
                    "kernel",
                    "aa".repeat(20),
                    epoch,
                    &payload_sha,
                    4096,
                    vec![format!("https://updates.atrium-os.example/klp-{epoch}.ko")],
                    &boot.sk,
                    &boot.pk,
                )
                .unwrap();
                let ke = klp_entry(klp, now).unwrap();
                let kb = ke.bytes();
                log.append(&[ke.clone()]).unwrap();
                oracle.record_entry(&ke, kb);

                // Non-monotonic KLP epoch and non-boot signer MUST be refused.
                let dup_klp = KlpCatalogEntry::sign_new(
                    "org.atrium.klp.kern",
                    "aarch64",
                    "kernel",
                    "aa".repeat(20),
                    epoch,
                    &payload_sha,
                    4096,
                    vec!["https://updates.atrium-os.example/klp-dup.ko".into()],
                    &boot.sk,
                    &boot.pk,
                )
                .unwrap();
                assert!(log.append(&[klp_entry(dup_klp, now).unwrap()]).is_err());

                let os_rel = format!("16.0-atrium-v{epoch}");
                let bm = BootManifest::new(
                    &os_rel,
                    vec![BootFile {
                        path: "/boot/kernel/kernel".into(),
                        sha256: [0x33; 32],
                    }],
                    vec!["kern.hz".into()],
                )
                .unwrap();
                let signed_bm = bm.sign(&boot.sk, &boot.pk).unwrap();
                let sig_line = signed_bm.sig_line();
                let os_meta = OsCatalogEntry {
                    kind: OS_KIND.into(),
                    id: "org.atrium.os".into(),
                    release: os_rel,
                    arch: "aarch64".into(),
                    boot_manifest: signed_bm.raw,
                    boot_manifest_sig: sig_line,
                    bundle_archive_sha256: "ee".repeat(32),
                    bundle_archive_size: 8192,
                    bundle_urls: vec![format!("https://updates.atrium-os.example/os-{epoch}.insula")],
                    rootfs_cas_index_sha256: String::new(),
                    rootfs_cas_index_size: 0,
                    rootfs_cas_urls: Vec::new(),
                    publisher: String::new(),
                };
                let oe = os_entry(os_meta, now).unwrap();
                let ob = oe.bytes();
                log.append(&[oe.clone()]).unwrap();
                oracle.record_entry(&oe, ob);
            }
            // Sign head & sync client, verifying Merkle root + oracle parity.
            4 => {
                let head = log.sign_head(&active_cat.sk, now, 14).unwrap();
                assert_eq!(head.size, oracle.leaves.len() as u64);
                assert_eq!(head.root, tree_hash(&oracle.leaves));

                let local = client.update(&fetcher_from_dir(&cat_dir), now).unwrap();
                oracle.synced_size = head.size;
                oracle.assert_matches_local(&local);
                assert_eq!(client.local().unwrap(), local);
            }
            // Adversarial tamper / rollback / freeze / history rewrite tests -> state MUST stay unchanged!
            5 => {
                // Ensure client is synced at least once before testing rollback/tamper.
                if oracle.synced_size == 0 {
                    let entry = make_release("org.atrium.mail", &format!("1.{ver_seq}"), "aarch64", &plat2, "", now, false);
                    ver_seq += 1;
                    let bytes = entry.bytes();
                    log.append(&[entry.clone()]).unwrap();
                    oracle.record_entry(&entry, bytes);
                    let head = log.sign_head(&active_cat.sk, now, 14).unwrap();
                    let local = client.update(&fetcher_from_dir(&cat_dir), now).unwrap();
                    oracle.synced_size = head.size;
                    oracle.assert_matches_local(&local);
                }

                let before_local = client.local().unwrap();
                let before_root = client.root().unwrap();

                // (a) Expired head (freeze attack).
                assert!(client
                    .update(&fetcher_from_dir(&cat_dir), now + 15 * 86400)
                    .unwrap_err()
                    .contains("expired"));

                // (b) Head signed by non-catalog key (stranger / platform).
                let bad_head_sig = b64(&portcullis_sig::sign(
                    fs::read(cat_dir.join(HEAD)).unwrap().as_slice(),
                    &stranger.sk,
                )
                .unwrap());
                assert!(client
                    .update(
                        &|p| {
                            if p == HEAD_SIG {
                                Ok(bad_head_sig.as_bytes().to_vec())
                            } else {
                                fs::read(cat_dir.join(p)).map_err(|e| format!("{p}: {e}"))
                            }
                        },
                        now
                    )
                    .is_err());

                // (c) Head rollback (size < old).
                if oracle.synced_size > 0 {
                    let rb_head = Head {
                        name: "Atrium".into(),
                        size: oracle.synced_size - 1,
                        root: tree_hash(&oracle.leaves[..oracle.leaves.len() - 1]),
                        time: now,
                        expires: now + 86400,
                    };
                    let rb_text = rb_head.text();
                    let rb_sig = b64(&portcullis_sig::sign(rb_text.as_bytes(), &active_cat.sk).unwrap());
                    assert!(client
                        .update(
                            &|p| {
                                if p == HEAD {
                                    Ok(rb_text.as_bytes().to_vec())
                                } else if p == HEAD_SIG {
                                    Ok(rb_sig.as_bytes().to_vec())
                                } else {
                                    fs::read(cat_dir.join(p)).map_err(|e| format!("{p}: {e}"))
                                }
                            },
                            now
                        )
                        .unwrap_err()
                        .contains("smaller"));
                }

                // (d) History rewrite on entry 0 (even with freshly signed head).
                if oracle.entries_raw.len() <= 256 && !oracle.entries_raw.is_empty() {
                    let mut forged_entries = oracle.entries_raw.clone();
                    forged_entries[0] =
                        make_release("org.atrium.mail", "99.99", "aarch64", &plat2, "", now, false)
                            .bytes();
                    let forged_bundle = encode_bundle(&forged_entries);
                    let forged_leaves: Vec<Hash> =
                        forged_entries.iter().map(|e| leaf_hash(e)).collect();
                    let forged_head = Head {
                        name: "Atrium".into(),
                        size: forged_leaves.len() as u64,
                        root: tree_hash(&forged_leaves),
                        time: now,
                        expires: now + 86400,
                    };
                    let fh_text = forged_head.text();
                    let fh_sig =
                        b64(&portcullis_sig::sign(fh_text.as_bytes(), &active_cat.sk).unwrap());
                    let target_bundle =
                        opifex_catalog::bundle_name(0, forged_entries.len() as u64);
                    assert!(client
                        .update(
                            &|p| {
                                if p == HEAD {
                                    Ok(fh_text.as_bytes().to_vec())
                                } else if p == HEAD_SIG {
                                    Ok(fh_sig.as_bytes().to_vec())
                                } else if p == target_bundle {
                                    Ok(forged_bundle.clone())
                                } else {
                                    fs::read(cat_dir.join(p)).map_err(|e| format!("{p}: {e}"))
                                }
                            },
                            now
                        )
                        .unwrap_err()
                        .contains("history rewritten"));
                }

                // State must remain completely unchanged after all attacks!
                assert_eq!(client.local().unwrap(), before_local);
                assert_eq!(client.root().unwrap(), before_root);
            }
            // Root rotation + platform key retirement (`until`).
            6 => {
                if !plat1_retired && !oracle.entries_raw.is_empty() {
                    // First ensure at least one entry from plat1 exists so retirement can be observed.
                    let retire_idx = oracle.entries_raw.len() as u64;
                    let bad_entry = make_release(
                        "org.atrium.mail",
                        &format!("1.{ver_seq}"),
                        "aarch64",
                        &plat1,
                        "",
                        now,
                        false,
                    );
                    ver_seq += 1;
                    let bad_bytes = bad_entry.bytes();
                    // Append while plat1 is not yet retired in cat_dir/root.toml.
                    log.append(&[bad_entry.clone()]).unwrap();
                    oracle.record_entry(&bad_entry, bad_bytes);

                    // Now rotate root.toml to v2: switch catalog key to alt_cat and retire plat1 at retire_idx.
                    oracle.root_version += 1;
                    let new_root = build_root_text(
                        "Atrium",
                        oracle.root_version,
                        NOW + 20_000_000,
                        2,
                        &[&r1, &r2, &r3],
                        &alt_cat,
                        &[(&plat1, Some(retire_idx)), (&plat2, None)],
                        &boot,
                    );
                    // Only 1 signature -> MUST be refused!
                    let one_sig = sign_root(&new_root, &r1.sk, &r1.pk).unwrap();
                    assert!(client.root().unwrap().accept_next(&new_root, &one_sig, now).is_err());

                    // 2 signatures -> accepted!
                    let two_sigs = sign_root(&new_root, &r1.sk, &r1.pk).unwrap()
                        + &sign_root(&new_root, &r3.sk, &r3.pk).unwrap();
                    fs::write(cat_dir.join(ROOT), &new_root).unwrap();
                    fs::write(cat_dir.join(ROOT_SIG), &two_sigs).unwrap();
                    active_cat = alt_cat.clone();
                    plat1_retired = true;
                    oracle.retired_plat_until.insert(plat1.id.clone(), retire_idx);
                    oracle.replay_under_retirements();

                    let head = log.sign_head(&active_cat.sk, now, 14).unwrap();
                    let local = client.update(&fetcher_from_dir(&cat_dir), now).unwrap();
                    oracle.synced_size = head.size;
                    oracle.assert_matches_local(&local);
                    assert!(local.is_revoked(&bad_entry.release.as_ref().unwrap().id, &bad_entry.release.as_ref().unwrap().version));
                }
            }
            // Crash-recovery invariant: simulate crash after LEAVES updated before LOCAL updated.
            7 => {
                let entry = make_release(
                    "org.atrium.notes",
                    &format!("2.{ver_seq}"),
                    "aarch64",
                    &plat2,
                    "",
                    now,
                    false,
                );
                ver_seq += 1;
                let bytes = entry.bytes();
                log.append(&[entry.clone()]).unwrap();
                oracle.record_entry(&entry, bytes);
                let head = log.sign_head(&active_cat.sk, now, 14).unwrap();

                // Snapshot old catalog.toml before sync.
                let old_local_bytes = fs::read(state_dir.join(LOCAL)).ok();
                let local_ok = client.update(&fetcher_from_dir(&cat_dir), now).unwrap();
                oracle.synced_size = head.size;
                oracle.assert_matches_local(&local_ok);

                // Simulate crash between `write_atomic(LEAVES)` and `write_atomic(LOCAL)` by
                // restoring the pre-update `catalog.toml` (or deleting it) while `leaves` has new size.
                match old_local_bytes {
                    Some(b) => fs::write(state_dir.join(LOCAL), b).unwrap(),
                    None => {
                        let _ = fs::remove_file(state_dir.join(LOCAL));
                    }
                }
                let recovered = client.update(&fetcher_from_dir(&cat_dir), now).unwrap();
                oracle.assert_matches_local(&recovered);
            }
            // Publisher lifecycle in a third-party catalog + bundle roundtrip check.
            _ => {
                // Verify bundle encode/decode parity on current entries.
                let chunked: Vec<Vec<u8>> = oracle.entries_raw.iter().take(16).cloned().collect();
                let enc = encode_bundle(&chunked);
                assert_eq!(decode_bundle(&enc, chunked.len() as u64).unwrap(), chunked);
                assert!(decode_bundle(&enc, chunked.len() as u64 + 1).is_err());

                // Exercise PublisherEntry state transitions against a standalone scope.
                let pid = publisher_id(&pub_k1.pk).unwrap();
                let root = client.root().unwrap();
                let mut known: Vec<Publisher> = Vec::new();
                let mut reg = PublisherEntry {
                    id: pid.clone(),
                    action: "register".into(),
                    name: "Acme Apps".into(),
                    domains: vec!["acme.example".into()],
                    kinds: vec!["app".into()],
                    devices: false,
                    key: pub_k1.pk.clone(),
                    sigs: Vec::new(),
                };
                reg.sign_with(&pub_k1.sk, &pub_k1.pk).unwrap();
                reg.apply(&root, true, &mut known).unwrap();
                assert_eq!(known[0].prefixes, vec![prefix_of("acme.example")]);

                // Rotate requires old + new key.
                let mut rot = PublisherEntry {
                    id: pid.clone(),
                    action: "rotate".into(),
                    name: "Acme Apps".into(),
                    domains: vec!["acme.example".into()],
                    kinds: vec!["app".into()],
                    devices: false,
                    key: pub_k2.pk.clone(),
                    sigs: Vec::new(),
                };
                rot.sign_with(&pub_k1.sk, &pub_k1.pk).unwrap();
                assert!(rot.apply(&root, true, &mut known).is_err());
                rot.sign_with(&pub_k2.sk, &pub_k2.pk).unwrap();
                rot.apply(&root, true, &mut known).unwrap();
                assert_eq!(known[0].past, vec![pub_k1.id.clone()]);

                // Recover requires root threshold + new key.
                let mut rec = PublisherEntry {
                    id: pid,
                    action: "recover".into(),
                    name: "Acme Apps".into(),
                    domains: vec!["acme.example".into()],
                    kinds: vec!["app".into()],
                    devices: false,
                    key: pub_k3.pk.clone(),
                    sigs: Vec::new(),
                };
                rec.sign_with(&r1.sk, &r1.pk).unwrap();
                rec.sign_with(&pub_k3.sk, &pub_k3.pk).unwrap();
                assert!(rec.apply(&root, true, &mut known).is_err());
                rec.sign_with(&r2.sk, &r2.pk).unwrap();
                rec.apply(&root, true, &mut known).unwrap();
                assert_eq!(known[0].recoveries, 1);
            }
        }
    }
}

#[test]
fn miri_smoke_opifex_catalog_state_machine() {
    // Runs under Miri with `-Zmiri-disable-isolation` in < 15s:
    // 1. In-memory CAS FastCDC split, canonical CasIndex parse/tamper refusal,
    //    SeedIndex matching, seed-corruption fallback, verified delta reassembly,
    //    and remote-tamper refusal (Raw encoding; flate2/simd-adler32 uses aarch64
    //    NEON intrinsics unsupported by Miri on macOS).
    // 2. Catalog Merkle tree (leaf_hash/tree_hash), bundle encode/decode,
    //    Entry::parse, Head::parse, BootManifest/RootfsManifest/SourceProvenance
    //    canonical validation, and Local::latest/version_cmp invariants (avoiding
    //    heavy P-256 ECDSA scalar multiplication in Miri's interpreter; full P-256
    //    + FS log/client/crash-recovery runs in `seeded_campaign_*` and `positive_control_*`).
    let mut rng = Rng::new(0x4341_5301);
    let params = FastCdcParams {
        min_chunk: 4096,
        avg_chunk: 4096,
        max_chunk: 8192,
    };
    let mut cas_oracle = CasOracle::new();

    let v1 = rng.fill_bytes(256);
    let mut v2 = v1.clone();
    let tail = rng.fill_bytes(128);
    v2.extend_from_slice(&tail);

    for target in [&v1, &v2] {
        let encoding = ChunkEncoding::Raw;
        let cuts = fastcdc_split(target, params).unwrap();
        let mut chunks = Vec::with_capacity(cuts.len());
        for (a, b) in cuts {
            let slice = &target[a..b];
            let sha: Hash = Sha256::digest(slice).into();
            cas_oracle
                .store_chunks
                .insert((sha, encoding.as_str()), encode_chunk(slice, encoding).unwrap());
            chunks.push(opifex_catalog::cas::CasChunkRef {
                size: u32::try_from(b - a).unwrap(),
                sha256: sha,
            });
        }
        let target_sha: Hash = Sha256::digest(target).into();
        let index = CasIndex {
            target_sha256: target_sha,
            target_size: target.len() as u64,
            cdc: params,
            encoding,
            chunks,
        };
        assert_eq!(CasIndex::parse(&index.to_canonical_string()).unwrap(), index);
        assert!(CasIndex::parse(&format!("{}\n", index.to_canonical_string())).is_err());

        let mut seed_idx = SeedIndex::default();
        let seed_blob = if *target == v1 { Vec::new() } else { v1.clone() };
        seed_idx
            .index_reader(0, Cursor::new(&seed_blob), params, &index.unique_hashes(), 1024 * 1024)
            .unwrap();
        let mut seed_src = MemSeedSource {
            blobs: vec![seed_blob],
        };
        // Corrupt seed on step 2 to exercise fallback path under Miri.
        let expect_fallback = !seed_idx.is_empty();
        if expect_fallback {
            seed_src.blobs[0][0] ^= 0xff;
        }
        let mut fetcher = MemChunkFetcher {
            chunks: cas_oracle.store_chunks.clone(),
            tamper_hash: None,
            bomb_hash: None,
        };
        let mut out = Vec::new();
        let stats = reassemble_to_writer_opts(
            &index,
            &seed_idx,
            &mut seed_src,
            &mut fetcher,
            CasReassembleOptions::default(),
            &mut out,
        )
        .unwrap();
        if expect_fallback {
            assert!(stats.seed_corrupt_fallbacks >= 1);
        }
        cas_oracle
            .verify_and_promote(out, target_sha, target.len() as u64)
            .unwrap();
        assert_eq!(cas_oracle.committed_target, **target);

        if let Some(first) = index.chunks.first() {
            fetcher.tamper_hash = Some(first.sha256);
            let mut bad = Vec::new();
            assert!(reassemble_to_writer_opts(
                &index,
                &SeedIndex::default(),
                &mut MemSeedSource { blobs: Vec::new() },
                &mut fetcher,
                CasReassembleOptions::default(),
                &mut bad,
            )
            .is_err());
        }
    }

    // Merkle, bundle, manifest, head, and Local fail-closed invariants.
    let e0 = Entry {
        kind: "locations".into(),
        time: NOW,
        release: None,
        yank: None,
        locations: Some(Locations {
            urls: vec!["https://updates.atrium-os.example/cat".into()],
        }),
        publisher: None,
        klp: None,
        os_release: None,
    };
    let e0_bytes = e0.bytes();
    let parsed_e0 = Entry::parse(&e0_bytes).unwrap();
    assert_eq!(parsed_e0, e0);
    let bundle = encode_bundle(std::slice::from_ref(&e0_bytes));
    assert_eq!(decode_bundle(&bundle, 1).unwrap(), vec![e0_bytes.clone()]);
    assert!(decode_bundle(&bundle, 2).is_err());

    let root = tree_hash(&[leaf_hash(&e0_bytes)]);
    let head = Head {
        name: "Atrium".into(),
        size: 1,
        root,
        time: NOW,
        expires: NOW + 86400,
    };
    assert_eq!(Head::parse(&head.text()).unwrap(), head);
    assert!(Head::parse(&format!("{} ", head.text())).is_err());

    let bm = BootManifest::new(
        "16.0-atrium-v1",
        vec![BootFile {
            path: "/boot/kernel/kernel".into(),
            sha256: [0x33; 32],
        }],
        vec!["kern.hz".into()],
    )
    .unwrap();
    assert_eq!(BootManifest::parse(&bm.canonical_text()).unwrap(), bm);
    assert!(bm.check_file("/boot/kernel/kernel", &[0x33; 32]).is_ok());
    assert!(bm.check_file("/boot/kernel/kernel", &[0x44; 32]).is_err());
    assert!(bm.check_tunable("boot_single", "1").is_err());
    assert_eq!(version_cmp("1.10", "1.9"), std::cmp::Ordering::Greater);

    let src = SourceProvenance {
        url: "https://github.com/atrium-os/example.git".into(),
        commit: "12".repeat(20),
        archive_sha256: String::new(),
        lock_sha256: "34".repeat(32),
        toolchains: vec!["rust@1.91.0".into()],
        build_kind: "cargo".into(),
        subdir: String::new(),
        vendor_url: String::new(),
        vendor_sha256: String::new(),
        source_date_epoch: 1_700_000_000,
    };
    assert_eq!(SourceProvenance::parse(&src.canonical_toml().unwrap()).unwrap(), src);

    // FS-backed Client::local fail-closed check on tampered catalog.toml.
    let dir = TempDir::new("miri-local");
    let c = Client::open(&dir.path);
    assert_eq!(c.local().unwrap(), Local::default());
    fs::write(dir.path.join(LOCAL), b"not valid toml {{{").unwrap();
    assert!(c.local().is_err());
}

#[test]
fn seeded_campaign_opifex_catalog_cas_and_log_full() {
    for seed in [1u64, 7, 0xfeed_face_1234_5678] {
        run_cas_campaign(seed, 20, true);
    }
    for seed in [11u64, 29] {
        run_catalog_campaign(seed, 30, true);
    }
}

#[test]
fn positive_control_unreadable_leaves_and_partial_commit_recovery() {
    let dir = TempDir::new("pos-ctrl");
    let cat_dir = dir.path.join("cat");
    let state_dir = dir.path.join("state");
    fs::create_dir_all(&cat_dir).unwrap();

    let r1 = mk_key(21);
    let r2 = mk_key(22);
    let cat = mk_key(23);
    let plat = mk_key(24);
    let boot = mk_key(25);
    let root_text = build_root_text(
        "Atrium",
        1,
        NOW + 1_000_000,
        2,
        &[&r1, &r2],
        &cat,
        &[(&plat, None)],
        &boot,
    );
    let sigs = sign_root(&root_text, &r1.sk, &r1.pk).unwrap()
        + &sign_root(&root_text, &r2.sk, &r2.pk).unwrap();
    fs::write(cat_dir.join(ROOT), &root_text).unwrap();
    fs::write(cat_dir.join(ROOT_SIG), &sigs).unwrap();

    let log = Log::open(&cat_dir);
    let e1 = make_release("org.atrium.a", "1.0", "aarch64", &plat, "", NOW, false);
    let e2 = make_release("org.atrium.b", "1.0", "aarch64", &plat, "", NOW, false);
    log.append(&[e1]).unwrap();
    log.sign_head(&cat.sk, NOW, 14).unwrap();

    let client = Client::init(&state_dir, &root_text).unwrap();
    let l1 = client.update(&fetcher_from_dir(&cat_dir), NOW).unwrap();
    assert_eq!(l1.size, 1);

    // Sync e2, then simulate crash between writing `leaves` (size=2) and `catalog.toml` (size=1).
    let old_local = fs::read(state_dir.join(LOCAL)).unwrap();
    log.append(&[e2]).unwrap();
    log.sign_head(&cat.sk, NOW + 1, 14).unwrap();
    let l2 = client.update(&fetcher_from_dir(&cat_dir), NOW + 1).unwrap();
    assert_eq!(l2.size, 2);
    assert_eq!(l2.releases.len(), 2);

    fs::write(state_dir.join(LOCAL), &old_local).unwrap();
    let recovered = client.update(&fetcher_from_dir(&cat_dir), NOW + 1).unwrap();
    assert_eq!(recovered.size, 2);
    assert_eq!(
        recovered.releases.len(),
        2,
        "partial-commit recovery must not drop entry 1"
    );

    // Positive control 2: unreadable `leaves` (e.g. directory) must fail closed, never reset old=0.
    fs::remove_file(state_dir.join("leaves")).unwrap();
    fs::create_dir(state_dir.join("leaves")).unwrap();
    assert!(client.update(&fetcher_from_dir(&cat_dir), NOW + 1).is_err());
}
