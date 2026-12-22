#![deny(clippy::undocumented_unsafe_blocks)]

//! mkfs-tessera — format a file (or block device) as a Tessera volume.
//!
//! USAGE:
//!     mkfs-tessera [-j JOURNAL_SECTORS] PATH
//!     mkfs-tessera --create -s SIZE_MIB PATH
//!
//! `--create` allocates a new image of SIZE_MIB MiB at PATH (truncates
//! if it exists). Without `--create`, PATH must already exist; its
//! existing length determines the volume size (rounded down to a
//! 4 KiB sector boundary).

use std::io::Read;
use std::os::fd::FromRawFd;
use std::process::ExitCode;

use tessera_sys::{
    tessera_format_opts_t, tessera_seal_keys_make, tessera_volume_format,
    tessera_volume_format_sealed_opts, tessera_volume_seal_keys_free,
};
const TESSERA_INCOMPAT_KEY_GROUPS: u32 = 1u32 << 2;
/// format.h TESSERA_FEATURE_BACKUP: a backup disk (backup.md §12).
const TESSERA_FEATURE_BACKUP: u32 = 1u32 << 4;
use tessera_tools::{
    fd_of, file_size, format_uuid, make_io, open_file_rw, random_uuid_v4,
    DiskCtx, SECTOR_SIZE,
};

fn usage() -> ! {
    eprintln!(
        "usage: mkfs-tessera [-j JOURNAL_SECTORS] [--create -s SIZE_MIB] \\\n\
         \x20             [--seed-file NAME [--seed-inode N]] \\\n\
         \x20             [--sealed --key-fd FD [--suite xaes|xchacha] [--key-groups] [--backup] \\\n\
         \x20              [--key-id HEX32] [--uuid HEX32]] \\\n\
         \x20             [--hash-alg sha256|blake3] PATH"
    );
    std::process::exit(2);
}

fn parse_hex16(s: &str) -> Result<[u8; 16], String> {
    let clean: String = s.chars().filter(|&c| c != '-').collect();
    if clean.len() != 32 {
        return Err(format!("expected 32 hex chars, got '{}'", s));
    }
    let mut out = [0u8; 16];
    for (i, pair) in clean.as_bytes().chunks_exact(2).enumerate() {
        let hs = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
        out[i] = u8::from_str_radix(hs, 16).map_err(|e| format!("bad hex '{}': {e}", s))?;
    }
    Ok(out)
}

struct Args {
    path: String,
    journal_sectors: u64,
    create: Option<u64>, /* size in MiB if --create */
    seed_name: Option<String>,
    seed_inode: u64,
    seed_content: Option<String>,
    seed_chunk_size: u32,
    hash_alg: u32,
    sealed: bool,
    key_groups: bool,
    backup: bool,
    suite: u32,
    key_fd: Option<i32>,
    key_id: Option<[u8; 16]>,
    uuid: Option<[u8; 16]>,
}

fn parse_args() -> Args {
    let mut a = Args {
        path: String::new(), journal_sectors: 256, create: None,
        seed_name: None, seed_inode: 1000, seed_content: None,
        seed_chunk_size: 0, hash_alg: 1, /* default blake3 (2026-07-09) */
        sealed: false, key_groups: false, backup: false, suite: 1, key_fd: None,
        key_id: None, uuid: None,
    };
    let argv: Vec<_> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-j" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.journal_sectors = argv[i].parse().unwrap_or_else(|_| usage());
            }
            "--create" => a.create = Some(0),
            "-s" => {
                i += 1;
                if i >= argv.len() { usage(); }
                let mib: u64 = argv[i].parse().unwrap_or_else(|_| usage());
                a.create = Some(mib);
            }
            "--seed-file" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.seed_name = Some(argv[i].clone());
            }
            "--seed-inode" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.seed_inode = argv[i].parse().unwrap_or_else(|_| usage());
            }
            "--seed-content" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.seed_content = Some(argv[i].clone());
            }
            "--seed-chunk-size" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.seed_chunk_size = argv[i].parse().unwrap_or_else(|_| usage());
            }
            "--hash-alg" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.hash_alg = match argv[i].as_str() {
                    "sha256" => 0,
                    "blake3" => 1,
                    _ => usage(),
                };
            }
            "--sealed" => a.sealed = true,
            "--key-groups" => a.key_groups = true,
            "--backup" => a.backup = true,
            "--suite" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.suite = match argv[i].as_str() {
                    "xaes" => 1,
                    "xchacha" => 2,
                    _ => usage(),
                };
            }
            "--key-fd" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.key_fd = Some(argv[i].parse().unwrap_or_else(|_| usage()));
            }
            "--key-id" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.key_id = Some(parse_hex16(&argv[i]).unwrap_or_else(|_| usage()));
            }
            "--uuid" => {
                i += 1;
                if i >= argv.len() { usage(); }
                a.uuid = Some(parse_hex16(&argv[i]).unwrap_or_else(|_| usage()));
            }
            "-h" | "--help" => usage(),
            arg if !arg.starts_with('-') => a.path = arg.to_string(),
            _ => usage(),
        }
        i += 1;
    }
    if a.path.is_empty() { usage(); }
    if a.create == Some(0) {
        eprintln!("error: --create requires -s SIZE_MIB");
        std::process::exit(2);
    }
    a
}

fn run() -> Result<(), String> {
    let args = parse_args();

    if let Some(mib) = args.create {
        // Block / character devices: skip truncate + set_len; the
        // kernel rejects both. Detect by trying to stat the path —
        // if it exists and its st_mode is BLK/CHR, skip allocation
        // and let the existing device geometry drive total_sectors
        // below (file_size uses DIOCGMEDIASIZE on FreeBSD).
        let is_dev = std::fs::metadata(&args.path)
            .map(|m| {
                use std::os::unix::fs::FileTypeExt;
                m.file_type().is_block_device() ||
                m.file_type().is_char_device()
            })
            .unwrap_or(false);
        if !is_dev {
            let f = std::fs::OpenOptions::new()
                .read(true).write(true).create(true).truncate(true)
                .open(&args.path)
                .map_err(|e| format!("create {}: {e}", args.path))?;
            f.set_len(mib * 1024 * 1024)
                .map_err(|e| format!("set_len: {e}"))?;
        }
    }

    let f = open_file_rw(&args.path)
        .map_err(|e| format!("open {}: {e}", args.path))?;
    let bytes = file_size(&f).map_err(|e| format!("stat: {e}"))?;
    let total_sectors = bytes / SECTOR_SIZE;
    if total_sectors < 4 + args.journal_sectors + 32 {
        return Err(format!(
            "image too small: {total_sectors} sectors; need at least \
             {} for the chosen journal", 4 + args.journal_sectors + 32));
    }

    let uuid = match args.uuid {
        Some(u) => u,
        None => random_uuid_v4().map_err(|e| format!("uuid: {e}"))?,
    };
    let mut ctx = DiskCtx::ro(fd_of(&f));
    let io = make_io(&mut ctx);

    /* Seed-name and seed-content bytes must outlive the format call. */
    let seed_bytes: Option<Vec<u8>> = args.seed_name.as_ref()
        .map(|s| s.as_bytes().to_vec());
    let (seed_ptr, seed_len) = match &seed_bytes {
        Some(b) => (b.as_ptr(), b.len() as u16),
        None    => (std::ptr::null(), 0u16),
    };
    let content_bytes: Option<Vec<u8>> = args.seed_content.as_ref()
        .map(|s| s.as_bytes().to_vec());
    let (content_ptr, content_len) = match &content_bytes {
        Some(b) => (b.as_ptr(), b.len()),
        None    => (std::ptr::null(), 0usize),
    };

    let opts = tessera_format_opts_t {
        total_sectors,
        journal_sectors: args.journal_sectors,
        volume_uuid: uuid,
        seed_dirent_name:     seed_ptr,
        seed_dirent_name_len: seed_len,
        seed_dirent_inode:    args.seed_inode,
        seed_content_data:    content_ptr,
        seed_content_len:     content_len,
        seed_chunk_size:      args.seed_chunk_size,
        hash_alg:             args.hash_alg,
        features:             if args.backup { TESSERA_FEATURE_BACKUP } else { 0 },
    };
    if args.backup && !args.sealed {
        return Err("--backup needs --sealed (a backup disk is a sealed volume)".into());
    }
    if args.sealed {
        tessera_tools::crypt::install();
        let fd = args.key_fd.ok_or("--sealed requires --key-fd FD")?;
        if fd < 0 {
            return Err("invalid negative --key-fd".into());
        }
        // SAFETY: caller passed open file descriptor on --key-fd.
        let kf = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut vk = Vec::with_capacity(33);
        kf.take(33).read_to_end(&mut vk).map_err(|e| format!("read --key-fd {fd}: {e}"))?;
        if vk.len() != 32 {
            return Err(format!("--key-fd {fd} must provide exactly 32 bytes (got {})", vk.len()));
        }
        let kid = args.key_id.unwrap_or([0u8; 16]);
        let mut sk_err: std::os::raw::c_int = 0;
        // SAFETY: `vk` is 32 bytes, `uuid` and `kid` are 16 bytes, and `&mut sk_err` is valid.
        let seal = unsafe {
            tessera_seal_keys_make(args.suite, vk.as_ptr(), uuid.as_ptr(), kid.as_ptr(), &mut sk_err)
        };
        for b in vk.iter_mut() {
            // SAFETY: plain bytes; volatile wipe so volume key leaves memory.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        if seal.is_null() {
            return Err(format!("tessera_seal_keys_make failed: errno={sk_err}"));
        }
        let extra = if args.key_groups { TESSERA_INCOMPAT_KEY_GROUPS } else { 0 };
        // SAFETY: `io`, `opts`, and non-null `seal` are valid for the format call.
        let r = unsafe { tessera_volume_format_sealed_opts(&io, &opts, seal, extra) };
        // SAFETY: `seal` is a valid seal-keys handle consumed by free.
        unsafe { tessera_volume_seal_keys_free(seal) };
        if r != 0 {
            return Err(format!("tessera_volume_format_sealed_opts failed: errno={r}"));
        }
    } else {
        // SAFETY: `io` points to live `ctx` and `opts` (with any seed pointers) outlives the call.
        let r = unsafe { tessera_volume_format(&io, &opts) };
        if r != 0 {
            return Err(format!("tessera_volume_format failed: errno={r}"));
        }
    }
    /* drop f here flushes via O_SYNC */

    println!("formatted {}", args.path);
    println!("  total_sectors:   {total_sectors}");
    println!("  journal_sectors: {}", args.journal_sectors);
    println!("  uuid:            {}", format_uuid(&uuid));
    println!("  hash_alg:        {}", if args.hash_alg == 1 { "blake3" } else { "sha256" });
    if let Some(ref name) = args.seed_name {
        println!("  seeded:          /{} -> inode {} ({} bytes content)",
            name, args.seed_inode, content_len);
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("mkfs-tessera: {e}"); ExitCode::FAILURE }
    }
}
