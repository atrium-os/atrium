use std::fs;
use std::process::Command;

use atrium_liveupd::ab_boot::{
    reboot_ab_with_options, AbBootError, AbBootState, RebootAbRequest, Slot, TpmTier,
};
use atrium_liveupd::klp_driver::{KlpBackend, KlpError, KlpStatusSnapshot};
use atrium_liveupd::kexec::{
    enforce_tier_n_only, parse_kernel_elf64, parse_vm_phys_segs, stage_kexec_kernel,
    stage_kexec_kernel_with_options, validate_segments_in_phys_segs, KexecError, SecurityTier,
    KEXEC_SEGMENT_MAX,
};
use atrium_liveupd::kexec_stub::{
    build_freebsd_arm64_kexec_plan, is_freebsd_arm64_kva_elf, FreeBsdArm64BootParams,
    ARM64_TRAMPOLINE_INSNS, FREEBSD_ARM64_KERNBASE, FREEBSD_ARM64_KERNEL_ALIGN,
    FREEBSD_ARM64_TRAMP_SIZE, MODINFOMD_DTBP, MODINFOMD_ENVP, MODINFOMD_HOWTO, MODINFOMD_KERNEND,
    MODINFO_ADDR, MODINFO_END, MODINFO_METADATA, MODINFO_NAME, MODINFO_SIZE, MODINFO_TYPE,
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

#[test]
fn freebsd_arm64_kva_kexec_plan_relocates_builds_modulep_and_validates_trampoline() {
    // Realistic FreeBSD arm64 ELF64:
    // - Segment 0 (RX text): p_vaddr = KERNBASE + 0x1c0 (unaligned text_start), p_paddr = same
    // - Segment 1 (RW data+bss): p_vaddr = KERNBASE + 0x2080 (sub-page aligned), unaligned p_memsz
    let seg0_off = 0x1c0usize;
    let seg0_bytes = vec![0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let seg1_off = 0x1080usize;
    let seg1_bytes = vec![0xaau8, 0xbb, 0xcc, 0xdd];
    let e_entry = FREEBSD_ARM64_KERNBASE + 0x1c4;

    let mut elf = build_elf64(
        183, // EM_AARCH64
        e_entry,
        &[
            PhdrSpec {
                p_type: 1, // PT_LOAD RX
                p_flags: 5,
                p_offset: seg0_off as u64,
                p_vaddr: FREEBSD_ARM64_KERNBASE + 0x1c0,
                p_paddr: FREEBSD_ARM64_KERNBASE + 0x1c0,
                p_filesz: seg0_bytes.len() as u64,
                p_memsz: 0x1000,
            },
            PhdrSpec {
                p_type: 1, // PT_LOAD RW with sub-page offset and BSS tail
                p_flags: 6,
                p_offset: seg1_off as u64,
                p_vaddr: FREEBSD_ARM64_KERNBASE + 0x2080,
                p_paddr: FREEBSD_ARM64_KERNBASE + 0x2080,
                p_filesz: seg1_bytes.len() as u64,
                p_memsz: 0x1230,
            },
        ],
        0x2000,
    );
    elf[seg0_off..seg0_off + seg0_bytes.len()].copy_from_slice(&seg0_bytes);
    elf[seg1_off..seg1_off + seg1_bytes.len()].copy_from_slice(&seg1_bytes);

    assert!(is_freebsd_arm64_kva_elf(&elf).unwrap());

    let phys_segs = parse_vm_phys_segs(SYNTHETIC_PHYS_SEGS).unwrap();
    // Minimal synthetic FDT blob (magic 0xd00dfeed, totalsize 40).
    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&[0xd0, 0x0d, 0xfe, 0xed]);
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());

    let plan = build_freebsd_arm64_kexec_plan(
        &elf,
        &phys_segs,
        &FreeBsdArm64BootParams {
            boothowto: 0x1000,
            kenv: &[("acpi.rsdp", "0x41000000"), ("vfs.root.mountfrom", "tessera:root")],
            dtb_bytes: Some(&dtb),
        },
    )
    .unwrap();

    // Verify 2 MiB alignment of kernel_pa, trampoline seg 0, and ascending physical addresses.
    assert_eq!(plan.segments.len(), 3);
    assert_eq!(plan.tramp_pa, 0x4000_0000);
    assert_eq!(plan.segments[0].mem_paddr, plan.tramp_pa);
    assert_eq!(plan.segments[0].memsz, FREEBSD_ARM64_TRAMP_SIZE);
    assert_eq!(plan.kernel_pa % FREEBSD_ARM64_KERNEL_ALIGN, 0);
    assert_eq!(plan.kernel_pa, 0x4020_0000);
    assert_eq!(plan.kernel_entry_pa, plan.kernel_pa + 0x1c4);
    assert_eq!(plan.segments[1].mem_paddr, plan.kernel_pa);
    assert!(plan.segments[2].mem_paddr >= plan.kernel_pa + plan.segments[1].memsz as u64);

    // Verify relocated PT_LOAD bytes inside contiguous kernel buffer.
    let kbuf = &plan.segments[1].data;
    assert_eq!(&kbuf[0x1c0..0x1c0 + seg0_bytes.len()], seg0_bytes.as_slice());
    assert_eq!(&kbuf[0x2080..0x2080 + seg1_bytes.len()], seg1_bytes.as_slice());
    assert!(kbuf[0x2080 + seg1_bytes.len()..0x2080 + 0x1230].iter().all(|&b| b == 0));

    // Verify modulep KVA is >= KERNBASE and preload_metadata parses cleanly per subr_module.c.
    assert!(plan.modulep_va >= FREEBSD_ARM64_KERNBASE);
    assert_eq!(
        plan.modulep_va - FREEBSD_ARM64_KERNBASE,
        plan.modulep_pa - plan.kernel_pa
    );
    let meta_seg = &plan.segments[2];
    let mod_off = (plan.modulep_pa - meta_seg.mem_paddr) as usize;
    let mod_bytes = &meta_seg.data[mod_off..];
    let mut cur = 0usize;
    let mut saw = Vec::new();
    loop {
        let tag = u32::from_le_bytes(mod_bytes[cur..cur + 4].try_into().unwrap());
        let len = u32::from_le_bytes(mod_bytes[cur + 4..cur + 8].try_into().unwrap()) as usize;
        if tag == MODINFO_END && len == 0 {
            break;
        }
        let payload = &mod_bytes[cur + 8..cur + 8 + len];
        match tag {
            MODINFO_NAME => assert_eq!(payload, b"kernel\0"),
            MODINFO_TYPE => assert_eq!(payload, b"elf kernel\0"),
            MODINFO_ADDR => assert_eq!(
                u64::from_le_bytes(payload.try_into().unwrap()),
                FREEBSD_ARM64_KERNBASE
            ),
            MODINFO_SIZE => assert_eq!(
                u64::from_le_bytes(payload.try_into().unwrap()),
                plan.kernel_span
            ),
            x if x == (MODINFO_METADATA | MODINFOMD_HOWTO) => {
                assert_eq!(u32::from_le_bytes(payload.try_into().unwrap()), 0x1000)
            }
            x if x == (MODINFO_METADATA | MODINFOMD_ENVP) => {
                assert_eq!(u64::from_le_bytes(payload.try_into().unwrap()), plan.envp_va)
            }
            x if x == (MODINFO_METADATA | MODINFOMD_DTBP) => assert_eq!(
                u64::from_le_bytes(payload.try_into().unwrap()),
                plan.dtbp_va.unwrap()
            ),
            x if x == (MODINFO_METADATA | MODINFOMD_KERNEND) => assert_eq!(
                u64::from_le_bytes(payload.try_into().unwrap()),
                plan.kernend_va
            ),
            other => panic!("unexpected modinfo tag {other:#x}"),
        }
        saw.push(tag);
        let step = (8 + len + 7) & !7;
        cur += step;
    }
    assert_eq!(
        saw,
        vec![
            MODINFO_NAME,
            MODINFO_TYPE,
            MODINFO_ADDR,
            MODINFO_SIZE,
            MODINFO_METADATA | MODINFOMD_HOWTO,
            MODINFO_METADATA | MODINFOMD_ENVP,
            MODINFO_METADATA | MODINFOMD_DTBP,
            MODINFO_METADATA | MODINFOMD_KERNEND,
        ]
    );

    // Verify exact 32-bit AArch64 trampoline instruction encodings and literal pool.
    let tramp = &plan.segments[0].data;
    assert_eq!(tramp.len(), FREEBSD_ARM64_TRAMP_SIZE);
    for (idx, expected) in ARM64_TRAMPOLINE_INSNS.iter().enumerate() {
        let word = u32::from_le_bytes(tramp[idx * 4..idx * 4 + 4].try_into().unwrap());
        assert_eq!(word, *expected, "trampoline insn {idx} mismatch");
    }
    assert_eq!(
        u64::from_le_bytes(tramp[0x20..0x28].try_into().unwrap()),
        plan.modulep_va
    );
    assert_eq!(
        u64::from_le_bytes(tramp[0x28..0x30].try_into().unwrap()),
        plan.kernel_entry_pa
    );
}

#[test]
fn kexec_stage_only_cli_supports_kva_dry_run_and_refuses_tpm_or_non_tier_n() {
    let dir = tempfile::tempdir().unwrap();
    let boot_dir = dir.path().join("boot");
    let ab_state_path = dir.path().join("private/ab-state.json");
    let state_path = dir.path().join("private/state.json");
    let snapshot_path = dir.path().join("status.json");
    let tpm_dev = dir.path().join("tpm0");
    let absent_tpm = dir.path().join("no-tpm0");
    let phys_file = dir.path().join("vm.phys_segs");

    fs::write(&tpm_dev, b"tpm").unwrap();
    fs::write(&phys_file, SYNTHETIC_PHYS_SEGS).unwrap();
    fs::create_dir_all(boot_dir.join("kernel.B")).unwrap();

    let kva_elf = build_elf64(
        183,
        FREEBSD_ARM64_KERNBASE + 0x100,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0x100,
            p_vaddr: FREEBSD_ARM64_KERNBASE + 0x100,
            p_paddr: FREEBSD_ARM64_KERNBASE + 0x100,
            p_filesz: 256,
            p_memsz: 0x2000,
        }],
        0x1000,
    );
    let kpath = boot_dir.join("kernel.B/kernel");
    fs::write(&kpath, &kva_elf).unwrap();

    let mut ab = AbBootState::default();
    ab.active_slot = Some(Slot::A);
    ab.pending_slot = Some(Slot::B);
    ab.save_root_only(&ab_state_path).unwrap();

    // stage_kexec_kernel_with_options dry_run + stage_only works on Tier N.
    let phys_segs = parse_vm_phys_segs(SYNTHETIC_PHYS_SEGS).unwrap();
    let out = stage_kexec_kernel_with_options(
        &kpath,
        &absent_tpm,
        SecurityTier::TierN,
        Some(&phys_segs),
        true,
        true,
    )
    .unwrap();
    assert_eq!(out.action, "kexec_stage_only_dry_run");
    assert_eq!(out.segment_count, 3);
    assert_eq!(out.entry_paddr, 0x4000_0000);
    assert!(!out.staged);

    // CLI `--kexec --stage-only --dry-run` succeeds on Tier N.
    let bin = env!("CARGO_BIN_EXE_atrium-liveupd");
    let ok_cli = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--kexec",
            "--stage-only",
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
        ok_cli.status.success(),
        "cli stderr: {}",
        String::from_utf8_lossy(&ok_cli.stderr)
    );
    let json_ok: serde_json::Value = serde_json::from_slice(&ok_cli.stdout).unwrap();
    assert_eq!(json_ok["action"], "kexec_stage_only_dry_run");
    assert_eq!(json_ok["kexec"]["segment_count"], 3);
    assert_eq!(json_ok["staged"], false);
    assert_eq!(json_ok["executed"], false);

    // CLI `--kexec --stage-only` MUST refuse when /dev/tpm0 exists (even with --dry-run).
    let ref_tpm = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--kexec",
            "--stage-only",
            "--dry-run",
            "--json",
            "--tpm-dev",
            tpm_dev.to_str().unwrap(),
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
    assert!(!ref_tpm.status.success());
    let json_tpm: serde_json::Value = serde_json::from_slice(&ref_tpm.stdout).unwrap();
    assert_eq!(json_tpm["action"], "refused_tpm_requires_cold_reboot");

    // CLI `--kexec --stage-only` MUST refuse when SecurityTier != TierN.
    let ref_tier = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--kexec",
            "--stage-only",
            "--json",
            "--tpm-dev",
            absent_tpm.to_str().unwrap(),
            "--tpm-tier",
            "T",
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
    assert!(!ref_tier.status.success());
    let json_tier: serde_json::Value = serde_json::from_slice(&ref_tier.stdout).unwrap();
    assert_eq!(json_tier["action"], "refused_tpm_requires_cold_reboot");
}

#[test]
fn freebsd_arm64_kva_kexec_plan_rejects_malformed_and_undersized_phys_segs() {
    let phys_segs = parse_vm_phys_segs(SYNTHETIC_PHYS_SEGS).unwrap();

    // 1. Mixed physical + KVA PT_LOAD segments refused fail-closed.
    let mixed = build_elf64(
        183,
        FREEBSD_ARM64_KERNBASE,
        &[
            PhdrSpec {
                p_type: 1,
                p_flags: 5,
                p_offset: 0,
                p_vaddr: FREEBSD_ARM64_KERNBASE,
                p_paddr: FREEBSD_ARM64_KERNBASE,
                p_filesz: 256,
                p_memsz: 4096,
            },
            PhdrSpec {
                p_type: 1,
                p_flags: 6,
                p_offset: 0,
                p_vaddr: 0x4000_0000,
                p_paddr: 0x4000_0000,
                p_filesz: 256,
                p_memsz: 4096,
            },
        ],
        4096,
    );
    assert!(matches!(
        is_freebsd_arm64_kva_elf(&mixed),
        Err(KexecError::InvalidElf(_))
    ));

    // 2. Undersized vm.phys_segs (cannot fit 2 MiB alignment + kernel + metadata) rejected.
    let valid_kva = build_elf64(
        183,
        FREEBSD_ARM64_KERNBASE + 0x100,
        &[PhdrSpec {
            p_type: 1,
            p_flags: 5,
            p_offset: 0x100,
            p_vaddr: FREEBSD_ARM64_KERNBASE + 0x100,
            p_paddr: FREEBSD_ARM64_KERNBASE + 0x100,
            p_filesz: 256,
            p_memsz: 4096,
        }],
        4096,
    );
    let tiny_segs = parse_vm_phys_segs("SEGMENT 0:\nstart: 0x40000000\nend: 0x40100000\n").unwrap();
    assert!(matches!(
        build_freebsd_arm64_kexec_plan(&valid_kva, &tiny_segs, &FreeBsdArm64BootParams::default()),
        Err(KexecError::SegmentValidation(_))
    ));

    // 3. Bad DTB magic rejected fail-closed.
    assert!(matches!(
        build_freebsd_arm64_kexec_plan(
            &valid_kva,
            &phys_segs,
            &FreeBsdArm64BootParams {
                boothowto: 0,
                kenv: &[],
                dtb_bytes: Some(&[0u8; 64]),
            },
        ),
        Err(KexecError::SegmentValidation(_))
    ));
}
