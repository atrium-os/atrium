use std::fs;
use std::process::Command;

use atrium_liveupd::ab_boot::{
    reboot_ab_with_options, AbBootError, AbBootState, RebootAbRequest, Slot, TpmTier,
};
use atrium_liveupd::klp_driver::{KlpBackend, KlpError, KlpStatusSnapshot};
use atrium_liveupd::kexec::{
    enforce_tier_n_only, parse_kernel_elf64, parse_vm_phys_segs, stage_kexec_kernel,
    validate_segments_in_phys_segs, KexecError, SecurityTier, KEXEC_SEGMENT_MAX,
};

#[derive(Default)]
struct MockKlpBackend;

impl KlpBackend for MockKlpBackend {
    fn status(&self) -> Result<KlpStatusSnapshot, KlpError> {
        Ok(KlpStatusSnapshot {
            min_epoch: 1,
            active_epoch: 1,
            active_count: 0,
            transitions_ok: 0,
            transitions_timeout: 0,
            require_sig: true,
            verifier_registered: true,
            active_name: String::new(),
        })
    }
    fn apply(&self, _: &[u8], _: &[u8], _: u32) -> Result<(), KlpError> {
        Ok(())
    }
    fn revert(&self, _: &str, _: u32) -> Result<(), KlpError> {
        Ok(())
    }
}

struct PhdrSpec {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
}

fn build_elf64(machine: u16, entry: u64, phdrs: &[PhdrSpec], total_size: usize) -> Vec<u8> {
    let min_len = 64 + phdrs.len() * 56;
    let mut buf = vec![0u8; total_size.max(min_len)];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[7] = 9; // ELFOSABI_FREEBSD
    buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    buf[18..20].copy_from_slice(&machine.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    buf[24..32].copy_from_slice(&entry.to_le_bytes());
    buf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    buf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    buf[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());

    for (idx, p) in phdrs.iter().enumerate() {
        let base = 64 + idx * 56;
        buf[base..base + 4].copy_from_slice(&p.p_type.to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&p.p_flags.to_le_bytes());
        buf[base + 8..base + 16].copy_from_slice(&p.p_offset.to_le_bytes());
        buf[base + 16..base + 24].copy_from_slice(&p.p_vaddr.to_le_bytes());
        buf[base + 24..base + 32].copy_from_slice(&p.p_paddr.to_le_bytes());
        buf[base + 32..base + 40].copy_from_slice(&p.p_filesz.to_le_bytes());
        buf[base + 40..base + 48].copy_from_slice(&p.p_memsz.to_le_bytes());
        buf[base + 48..base + 56].copy_from_slice(&4096u64.to_le_bytes());
    }
    buf
}

const SYNTHETIC_PHYS_SEGS: &str = "\nSEGMENT 0:\n\nstart:     0x40000000\nend:       0x80000000\ndomain:    0\nfree list: 0xffff000000100000\n\nSEGMENT 1:\n\nstart:     0x80000000\nend:       0x100000000\ndomain:    0\nfree list: 0xffff000000100080\n";

#[test]
fn kexec_dry_run_validates_elf64_segments_against_synthetic_vm_phys_segs() {
    let dir = tempfile::tempdir().unwrap();
    let phys_segs = parse_vm_phys_segs(SYNTHETIC_PHYS_SEGS).unwrap();
    assert_eq!(phys_segs.len(), 2);
    assert_eq!(phys_segs[0].start, 0x4000_0000);
    assert_eq!(phys_segs[0].end, 0x8000_0000);
    assert_eq!(phys_segs[1].start, 0x8000_0000);
    assert_eq!(phys_segs[1].end, 0x1_0000_0000);

    // 2 PT_LOAD segments + 1 PT_NOTE (ignored) for EM_AARCH64 (183), with BSS expansion.
    let elf = build_elf64(
        183,
        0xffff_0000_0000_1080,
        &[
            PhdrSpec {
                p_type: 1, // PT_LOAD
                p_flags: 5,
                p_offset: 0,
                p_vaddr: 0xffff_0000_0000_0000,
                p_paddr: 0x4000_0000,
                p_filesz: 4096,
                p_memsz: 8192,
            },
            PhdrSpec {
                p_type: 4, // PT_NOTE (non-PT_LOAD ignored)
                p_flags: 4,
                p_offset: 512,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: 64,
                p_memsz: 64,
            },
            PhdrSpec {
                p_type: 1, // PT_LOAD in segment 1
                p_flags: 6,
                p_offset: 4096,
                p_vaddr: 0xffff_0000_0010_0000,
                p_paddr: 0x8000_0000,
                p_filesz: 4096,
                p_memsz: 4096,
            },
        ],
        8192,
    );

    let parsed = parse_kernel_elf64(&elf).unwrap();
    assert_eq!(parsed.machine, 183);
    assert_eq!(parsed.entry_paddr, 0x4000_1080);
    assert_eq!(parsed.segments.len(), 2);
    assert_eq!(parsed.total_filesz, 8192);
    assert_eq!(parsed.total_memsz, 12288);
    validate_segments_in_phys_segs(&parsed, &phys_segs).unwrap();

    let boot_dir = dir.path().join("boot");
    let ab_state_path = dir.path().join("private/ab-state.json");
    let state_path = dir.path().join("private/state.json");
    let snapshot_path = dir.path().join("status.json");
    let absent_tpm = dir.path().join("no-tpm0");
    let phys_file = dir.path().join("vm.phys_segs");

    fs::create_dir_all(boot_dir.join("kernel.B")).unwrap();
    let kernel_path = boot_dir.join("kernel.B/kernel");
    fs::write(&kernel_path, &elf).unwrap();
    fs::write(&phys_file, SYNTHETIC_PHYS_SEGS).unwrap();

    let kexec_out = stage_kexec_kernel(
        &kernel_path,
        &absent_tpm,
        SecurityTier::TierN,
        Some(&phys_segs),
        true,
    )
    .unwrap();
    assert_eq!(kexec_out.action, "kexec_dry_run");
    assert_eq!(kexec_out.entry_paddr, 0x4000_1080);
    assert_eq!(kexec_out.segment_count, 2);
    assert!(kexec_out.dry_run);
    assert!(!kexec_out.executed);

    let mut ab = AbBootState::default();
    ab.active_slot = Some(Slot::A);
    ab.pending_slot = Some(Slot::B);
    ab.save_root_only(&ab_state_path).unwrap();

    let out = reboot_ab_with_options(
        &RebootAbRequest {
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            tpm_dev_path: &absent_tpm,
            tier_aware: true,
            prefer_kexec: true,
            dry_run: true,
        },
        &MockKlpBackend,
        None,
        Some(SYNTHETIC_PHYS_SEGS),
    )
    .unwrap();
    assert_eq!(out.reboot_mode, "kexec");
    assert_eq!(out.action.as_deref(), Some("kexec_dry_run"));
    assert_eq!(out.kexec.as_ref().unwrap().entry_paddr, 0x4000_1080);

    // Also exercise CLI `atrium-liveupd reboot-ab --tier-aware --kexec --dry-run --phys-segs-file ... --json`.
    let bin = env!("CARGO_BIN_EXE_atrium-liveupd");
    let cli = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--kexec",
            "--dry-run",
            "--json",
            "--tpm-dev",
            absent_tpm.to_str().unwrap(),
            "--phys-segs-file",
            phys_file.to_str().unwrap(),
            "--boot-dir",
            boot_dir.to_str().unwrap(),
            "--ab-state",
            ab_state_path.to_str().unwrap(),
            "--state",
            state_path.to_str().unwrap(),
            "--snapshot",
            snapshot_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "cli stderr: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(json["reboot_mode"], "kexec");
    assert_eq!(json["action"], "kexec_dry_run");
    assert_eq!(json["kexec"]["segment_count"], 2);
    assert_eq!(json["kexec"]["entry_paddr"], 0x4000_1080);
}

#[test]
fn kexec_rejects_bad_elf_overlap_overflow_alignment_and_phys_segs_bounds() {
    let phys_segs = parse_vm_phys_segs(SYNTHETIC_PHYS_SEGS).unwrap();

    // 1. Bad magic / non-ELF64 / unsupported machine.
    assert!(matches!(
        parse_kernel_elf64(b"not-an-elf-at-all-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad-pad"),
        Err(KexecError::InvalidElf(_))
    ));
    let bad_mach = build_elf64(
        999,
        0x4000_0000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x4000_0000,
            p_paddr: 0x4000_0000,
            p_filesz: 4096,
            p_memsz: 4096,
        }],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&bad_mach),
        Err(KexecError::InvalidElf(_))
    ));

    // 2. Zero PT_LOAD segments.
    let zero_pt = build_elf64(
        62, // EM_X86_64
        0x4000_0000,
        &[PhdrSpec {
            p_type: 4,
            p_flags: 4,
            p_offset: 0,
            p_vaddr: 0,
            p_paddr: 0,
            p_filesz: 64,
            p_memsz: 64,
        }],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&zero_pt),
        Err(KexecError::InvalidElf(_))
    ));

    // 3. > 16 PT_LOAD segments.
    let too_many: Vec<PhdrSpec> = (0..=KEXEC_SEGMENT_MAX)
        .map(|i| PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x4000_0000 + (i as u64) * 0x1000,
            p_paddr: 0x4000_0000 + (i as u64) * 0x1000,
            p_filesz: 4096,
            p_memsz: 4096,
        })
        .collect();
    let too_many_elf = build_elf64(62, 0x4000_0000, &too_many, 4096);
    assert!(matches!(
        parse_kernel_elf64(&too_many_elf),
        Err(KexecError::InvalidElf(_))
    ));

    // 4. Unaligned p_paddr and unaligned p_memsz.
    let unaligned_pa = build_elf64(
        183,
        0x4000_0100,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x4000_0100,
            p_paddr: 0x4000_0100,
            p_filesz: 4096,
            p_memsz: 4096,
        }],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&unaligned_pa),
        Err(KexecError::InvalidElf(_))
    ));
    let unaligned_ms = build_elf64(
        183,
        0x4000_0000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x4000_0000,
            p_paddr: 0x4000_0000,
            p_filesz: 4096,
            p_memsz: 4100,
        }],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&unaligned_ms),
        Err(KexecError::InvalidElf(_))
    ));

    // 5. Checked p_paddr + p_memsz and p_offset + p_filesz overflow / past EOF.
    let pa_overflow = build_elf64(
        183,
        0xffff_ffff_ffff_f000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0xffff_ffff_ffff_f000,
            p_paddr: 0xffff_ffff_ffff_f000,
            p_filesz: 4096,
            p_memsz: 8192,
        }],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&pa_overflow),
        Err(KexecError::InvalidElf(_))
    ));
    let file_overflow = build_elf64(
        183,
        0x4000_0000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 2048,
            p_vaddr: 0x4000_0000,
            p_paddr: 0x4000_0000,
            p_filesz: 4096,
            p_memsz: 4096,
        }],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&file_overflow),
        Err(KexecError::InvalidElf(_))
    ));

    // 6. Overlapping physical segments rejected.
    let overlap_elf = build_elf64(
        183,
        0x4000_0000,
        &[
            PhdrSpec {
                p_type: 1,
                p_flags: 5,
                p_offset: 0,
                p_vaddr: 0x4000_0000,
                p_paddr: 0x4000_0000,
                p_filesz: 4096,
                p_memsz: 8192,
            },
            PhdrSpec {
                p_type: 1,
                p_flags: 6,
                p_offset: 0,
                p_vaddr: 0x4000_1000,
                p_paddr: 0x4000_1000,
                p_filesz: 4096,
                p_memsz: 4096,
            },
        ],
        4096,
    );
    assert!(matches!(
        parse_kernel_elf64(&overlap_elf),
        Err(KexecError::SegmentValidation(_))
    ));

    // 7. Segment spanning two adjacent vm.phys_segs entries rejected.
    let spanning_elf = build_elf64(
        183,
        0x7fff_f000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x7fff_f000,
            p_paddr: 0x7fff_f000,
            p_filesz: 4096,
            p_memsz: 8192, // 0x7fff_f000 .. 0x8000_1000 crosses 0x8000_0000 boundary!
        }],
        4096,
    );
    let parsed_span = parse_kernel_elf64(&spanning_elf).unwrap();
    assert!(matches!(
        validate_segments_in_phys_segs(&parsed_span, &phys_segs),
        Err(KexecError::SegmentValidation(_))
    ));

    // 8. Segment outside vm.phys_segs rejected.
    let outside_elf = build_elf64(
        183,
        0x1000_0000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x1000_0000,
            p_paddr: 0x1000_0000,
            p_filesz: 4096,
            p_memsz: 4096,
        }],
        4096,
    );
    let parsed_out = parse_kernel_elf64(&outside_elf).unwrap();
    assert!(matches!(
        validate_segments_in_phys_segs(&parsed_out, &phys_segs),
        Err(KexecError::SegmentValidation(_))
    ));
}

#[test]
fn kexec_refuses_tpm_dev_and_non_tier_n_with_json_action_and_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let tpm_dev = dir.path().join("tpm0");
    let absent_tpm = dir.path().join("no-tpm0");
    fs::write(&tpm_dev, b"tpm").unwrap();

    // Direct policy enforcement checks.
    assert!(matches!(
        enforce_tier_n_only(&tpm_dev, SecurityTier::TierN),
        Err(KexecError::RefusedTpmRequiresColdReboot(_))
    ));
    assert!(matches!(
        enforce_tier_n_only(&absent_tpm, SecurityTier::TierT),
        Err(KexecError::RefusedTpmRequiresColdReboot(_))
    ));
    assert!(matches!(
        enforce_tier_n_only(&absent_tpm, SecurityTier::TierM),
        Err(KexecError::RefusedTpmRequiresColdReboot(_))
    ));
    enforce_tier_n_only(&absent_tpm, SecurityTier::TierN).unwrap();

    // CLI refusal with --tpm-dev present + --kexec + --json: non-zero exit + explicit JSON action.
    let boot_dir = dir.path().join("boot");
    let ab_state_path = dir.path().join("private/ab-state.json");
    let state_path = dir.path().join("private/state.json");
    let snapshot_path = dir.path().join("status.json");
    fs::create_dir_all(boot_dir.join("kernel.B")).unwrap();
    let elf = build_elf64(
        183,
        0x4000_0000,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0,
            p_vaddr: 0x4000_0000,
            p_paddr: 0x4000_0000,
            p_filesz: 4096,
            p_memsz: 4096,
        }],
        4096,
    );
    fs::write(boot_dir.join("kernel.B/kernel"), &elf).unwrap();
    let mut ab = AbBootState::default();
    ab.active_slot = Some(Slot::A);
    ab.pending_slot = Some(Slot::B);
    ab.save_root_only(&ab_state_path).unwrap();

    let bin = env!("CARGO_BIN_EXE_atrium-liveupd");
    let cli_tpm = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--kexec",
            "--json",
            "--tpm-dev",
            tpm_dev.to_str().unwrap(),
            "--boot-dir",
            boot_dir.to_str().unwrap(),
            "--ab-state",
            ab_state_path.to_str().unwrap(),
            "--state",
            state_path.to_str().unwrap(),
            "--snapshot",
            snapshot_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!cli_tpm.status.success(), "kexec must exit non-zero on TPM");
    let json_tpm: serde_json::Value = serde_json::from_slice(&cli_tpm.stdout).unwrap();
    assert_eq!(json_tpm["action"], "refused_tpm_requires_cold_reboot");

    // Also refuse when SecurityTier != TierN (--tpm-tier M) even if /dev/tpm0 is absent.
    let cli_tier_m = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--kexec",
            "--json",
            "--tpm-dev",
            absent_tpm.to_str().unwrap(),
            "--tpm-tier",
            "M",
            "--boot-dir",
            boot_dir.to_str().unwrap(),
            "--ab-state",
            ab_state_path.to_str().unwrap(),
            "--state",
            state_path.to_str().unwrap(),
            "--snapshot",
            snapshot_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !cli_tier_m.status.success(),
        "kexec must exit non-zero when SecurityTier != TierN"
    );
    let json_m: serde_json::Value = serde_json::from_slice(&cli_tier_m.stdout).unwrap();
    assert_eq!(json_m["action"], "refused_tpm_requires_cold_reboot");
    assert!(matches!(
        reboot_ab_with_options(
            &RebootAbRequest {
                boot_dir: &boot_dir,
                ab_state_path: &ab_state_path,
                state_path: &state_path,
                snapshot_path: &snapshot_path,
                tpm_dev_path: &absent_tpm,
                tier_aware: true,
                prefer_kexec: true,
                dry_run: true,
            },
            &MockKlpBackend,
            Some(TpmTier::M),
            None,
        ),
        Err(AbBootError::RefusedTpmRequiresColdReboot(_))
    ));
}
