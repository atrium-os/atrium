use atrium_rdna4_cmd::{
    abs, dispatch_indirect, emit_dispatch, emit_dispatch_direct_only, op, regs, Blob, Dispatch,
    IndirectDispatch, SH_REG_START,
};

#[test]
fn register_offsets_match_known_absolute_addresses() {
    // Absolute dword addresses as Mesa/radv name them (R_00B830_COMPUTE_PGM_LO =
    // byte 0xB830 = dword 0x2E0C, R_00B800 = DISPATCH_INITIATOR, R_00B900 = USER_DATA_0).
    assert_eq!(abs(regs::COMPUTE_PGM_LO), 0xB830 / 4);
    assert_eq!(abs(regs::COMPUTE_DISPATCH_INITIATOR), 0xB800 / 4);
    assert_eq!(abs(regs::COMPUTE_USER_DATA_0), 0xB900 / 4);
    assert_eq!(abs(regs::COMPUTE_NUM_THREAD_X), 0xB81C / 4);
}

#[test]
fn dispatch_packets_are_well_formed() {
    let mut b = Blob::compute();
    emit_dispatch(&mut b, &Dispatch {
        shader_va: 0x1_0000_0000, vgprs: 3, user_sgprs: vec![0x1000, 0x1],
        threads: [64, 1, 1], groups: [1, 1, 1], wave32: true, wgp_mode: false, lds_bytes: 0, scratch: None,
    });
    b.pad(8);
    assert_eq!(b.dw.len() % 8, 0);
    // Walk the packets: every header is type 3 and the counts tile the blob.
    let mut i = 0;
    let mut saw_dispatch = false;
    while i < b.dw.len() {
        let h = b.dw[i];
        if h == 0xffff_1000 { i += 1; continue; }
        assert_eq!(h >> 30, 3, "dword {i}: {h:08x}");
        let body = ((h >> 16) & 0x3fff) as usize + 1;
        let opc = (h >> 8) & 0xff;
        if opc == 0x76 { assert!(b.dw[i + 1] < 0x400); }
        if opc == 0x15 { saw_dispatch = true; assert_eq!(b.dw[i + 4] & (1 << 15), 1 << 15); }
        i += 1 + body;
    }
    assert_eq!(i, b.dw.len());
    assert!(saw_dispatch);
    // PGM_LO written with va >> 8.
    let pos = b.dw.windows(2).position(|w| w[0] >> 8 & 0xff == 0x76 && w[1] == abs(regs::COMPUTE_PGM_LO) - SH_REG_START).unwrap();
    assert_eq!(b.dw[pos + 2], 0x0100_0000);
    // FWD_PROGRESS bit on RSRC1, INST_PREF_SIZE on RSRC3, and COMPUTE_DISPATCH_INTERLEAVE=64.
    let r1_pos = b.dw.windows(2).position(|w| w[0] >> 8 & 0xff == 0x76 && w[1] == abs(regs::COMPUTE_PGM_RSRC1) - SH_REG_START).unwrap();
    assert_ne!(b.dw[r1_pos + 2] & regs::compute_pgm_rsrc1::FWD_PROGRESS_MASK, 0);
    let r3_pos = b.dw.windows(2).position(|w| w[0] >> 8 & 0xff == 0x76 && w[1] == abs(regs::COMPUTE_PGM_RSRC3) - SH_REG_START).unwrap();
    assert_eq!(b.dw[r3_pos + 2], 16 << regs::compute_pgm_rsrc3::INST_PREF_SIZE_SHIFT);
    let il_pos = b.dw.windows(2).position(|w| w[0] >> 8 & 0xff == 0x76 && w[1] == abs(regs::COMPUTE_DISPATCH_INTERLEAVE) - SH_REG_START).unwrap();
    assert_eq!(b.dw[il_pos + 2], 64);
}

#[test]
fn acquire_all_matches_the_linux_mem_sync_packet() {
    let mut b = atrium_rdna4_cmd::Blob::compute();
    b.acquire_all();
    // PACKET3(ACQUIRE_MEM, 6) with the compute shader-type bit.
    assert_eq!(b.dw[0], (3 << 30) | (6 << 16) | (0x58 << 8) | 2);
    assert_eq!(&b.dw[1..], &[0, 0xffff_ffff, 0x00ff_ffff, 0, 0, 0xa, 0xc3b1]);

    let mut l1 = atrium_rdna4_cmd::Blob::compute();
    l1.acquire_l1();
    assert_eq!(l1.dw[7], (1 << 7) | (1 << 8) | (1 << 9));

    let mut wb = atrium_rdna4_cmd::Blob::compute();
    wb.wb_l2();
    assert_eq!(wb.dw[7], (1 << 4) | (1 << 15));
}

#[test]
fn dma_copy_and_fill_chunk_large_transfers() {
    let mut b = Blob::compute();
    let big = ((1u64 << 26) - 4) + 1024;
    b.dma_copy(0x2_0000_0000, 0x1_0000_0000, big);
    assert_eq!(b.dw.len(), 14);
    assert_eq!(b.dw[0], (3 << 30) | (5 << 16) | (0x50 << 8) | 2);
    assert_eq!(b.dw[6], ((1u32 << 26) - 4));
    assert_eq!(b.dw[7], (3 << 30) | (5 << 16) | (0x50 << 8) | 2);
    assert_eq!(b.dw[13], 1024);

    let mut bf = Blob::compute();
    bf.dma_fill(0x3_0000_0000, 4096, 0xdead_beef);
    assert_eq!(bf.dw.len(), 7);
    assert_eq!(bf.dw[0], (3 << 30) | (5 << 16) | (0x50 << 8) | 2);
    assert_eq!(bf.dw[2], 0xdead_beef);
    assert_eq!(bf.dw[4], 0x0000_0000);
    assert_eq!(bf.dw[5], 3);
    assert_eq!(bf.dw[6], 4096);
}

#[test]
fn dispatch_indirect_emits_mec_and_gfx_forms_and_validates() {
    let ind = IndirectDispatch {
        shader_va: 0x1_0000_0000,
        vgprs: 16,
        user_sgprs: vec![0x1000, 0x2000],
        threads: [64, 1, 1],
        indirect_va: 0x2_0000_1000,
        wave32: true,
        wgp_mode: false,
        lds_bytes: 1024,
        scratch: None,
    };

    // Compute queue (MEC): DISPATCH_INDIRECT carries va_lo, va_hi, initiator.
    let mut bc = Blob::compute();
    dispatch_indirect(&mut bc, &ind).unwrap();
    let n = bc.dw.len();
    assert_eq!(bc.dw[n - 4], bc.header(op::DISPATCH_INDIRECT, 3));
    assert_eq!(bc.dw[n - 3], 0x0000_1000);
    assert_eq!(bc.dw[n - 2], 0x2);
    assert_ne!(bc.dw[n - 1] & (1 << 15), 0); // CS_W32_EN

    // Graphics queue: compute SET_SH_REG, compute SET_BASE(1, indirect_va), then compute DISPATCH_INDIRECT(0, initiator).
    let mut bg = Blob::default();
    dispatch_indirect(&mut bg, &ind).unwrap();
    let ng = bg.dw.len();
    assert_ne!(bg.dw[0] & (1 << 1), 0, "SET_SH_REG must set shader_type=1 on GFX ring");
    assert_eq!(bg.dw[ng - 7], Blob::compute().header(op::SET_BASE, 3));
    assert_eq!(bg.dw[ng - 6], 1);
    assert_eq!(bg.dw[ng - 5], 0x0000_1000);
    assert_eq!(bg.dw[ng - 4], 0x2);
    assert_eq!(bg.dw[ng - 3], Blob::compute().header(op::DISPATCH_INDIRECT, 2));
    assert_eq!(bg.dw[ng - 2], 0);

    // Reject unaligned indirect VA or shader VA.
    let mut bad = Blob::compute();
    assert!(dispatch_indirect(
        &mut bad,
        &IndirectDispatch {
            indirect_va: 0x1002,
            ..ind.clone()
        }
    )
    .is_err());
    assert!(dispatch_indirect(
        &mut bad,
        &IndirectDispatch {
            shader_va: 0x1080,
            ..ind
        }
    )
    .is_err());
}

#[test]
fn regression_scratch_wave_bytes_checked() {
    assert!(atrium_rdna4_cmd::Scratch::try_wave_bytes(u32::MAX, 32).is_err());
    assert_eq!(atrium_rdna4_cmd::Scratch::try_wave_bytes(2, 32), Ok(256));
}

#[test]
fn write_timestamp_emits_verified_7_dword_gfx12_release_mem_and_validates() {
    let mut b = Blob::compute();
    b.write_timestamp(0x1_2345_6780, false).unwrap();
    assert_eq!(b.dw.len(), 8);
    assert_eq!(b.dw[0], b.header(op::RELEASE_MEM, 7));
    assert_eq!(b.dw[1], 0x28 | (5 << 8)); // BOTTOM_OF_PIPE_TS, EVENT_INDEX=5
    assert_eq!(b.dw[2], 3 << 29); // DATA_SEL=3 (GPU clock), INT_SEL=0 (none), DST_SEL=0
    assert_eq!(b.dw[3], 0x2345_6780);
    assert_eq!(b.dw[4], 0x1);
    assert_eq!(&b.dw[5..8], &[0, 0, 0]);

    let mut bf = Blob::default();
    bf.write_timestamp(0x2000_0000, true).unwrap();
    assert_eq!(bf.dw[0], bf.header(op::RELEASE_MEM, 7));
    assert_eq!(
        bf.dw[1],
        (1 << 20) | (1 << 21) | (1 << 22) | (3 << 25) | (5 << 8) | 0x14
    );
    assert_eq!(bf.dw[2], 3 << 29);

    assert!(bf.write_timestamp(0, false).is_err());
    assert!(bf.write_timestamp(0x1004, false).is_err());
    assert!(bf.write_timestamp(1 << 48, false).is_err());
    assert!(bf.write_timestamp((1 << 48) - 4, false).is_err());
}

#[test]
fn emit_dispatch_direct_only_emits_5_dword_packet_with_expected_initiator() {
    let mut b = Blob::compute();
    emit_dispatch_direct_only(&mut b, [64, 2, 1], [0, 0, 0], true);
    assert_eq!(b.dw.len(), 5);
    assert_eq!(b.dw[0], b.header(op::DISPATCH_DIRECT, 4));
    assert_eq!(&b.dw[1..4], &[64, 2, 1]);
    let expected_init = (1 << regs::compute_dispatch_initiator::COMPUTE_SHADER_EN_SHIFT)
        | (1 << regs::compute_dispatch_initiator::FORCE_START_AT_000_SHIFT)
        | (1 << regs::compute_dispatch_initiator::CS_W32_EN_SHIFT);
    assert_eq!(b.dw[4], expected_init);

    let mut w64 = Blob::compute();
    emit_dispatch(&mut w64, &Dispatch {
        shader_va: 0x1_0000_0000, vgprs: 4, user_sgprs: vec![0x1000, 0x1],
        threads: [64, 1, 1], groups: [2, 1, 1], wave32: false, wgp_mode: true, lds_bytes: 0, scratch: None,
    });
    let r1_pos = w64.dw.windows(2).position(|w| w[0] >> 8 & 0xff == 0x76 && w[1] == abs(regs::COMPUTE_PGM_RSRC1) - SH_REG_START).unwrap();
    assert_ne!(w64.dw[r1_pos + 2] & regs::compute_pgm_rsrc1::WGP_MODE_MASK, 0);
    assert_eq!(w64.dw[r1_pos + 2] & regs::compute_pgm_rsrc1::VGPRS_MASK, 0);
    let init_w64 = w64.dw.last().copied().unwrap();
    assert_eq!(init_w64 & (1 << regs::compute_dispatch_initiator::CS_W32_EN_SHIFT), 0);
}
