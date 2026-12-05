//! Live FreeBSD R9700 ABI v2.3 + Capsicum smoke verification binary.

#[cfg(target_os = "freebsd")]
fn main() {
    use atrium_gpu::amd::{
        enter_capsicum, GpuCtl, Quota, BIND_READONLY, BOQ_CPU_ACCESS, BOQ_IMPORTED, BOQ_SEALED,
        BO_CPU_ACCESS, BO_VRAM, ENGINE_COMPUTE, ENGINE_GFX,
    };
    use std::os::fd::{AsRawFd, IntoRawFd};

    const JAIL_ID: i32 = 77;
    const MIB: u64 = 1024 * 1024;
    let quota = Quota {
        vram_bytes: 512 * MIB,
        system_bytes: 512 * MIB,
        va_bytes: 4u64 << 30,
        max_vms: 4,
        max_queues: 8,
        max_syncobjs: 16,
        max_inflight: 16,
    };

    // 1. Open control node, set quota, mint unprivileged ClientFile, then drop control fd.
    let ctl = GpuCtl::open().expect("GpuCtl::open(/dev/atrium-gpu0ctl)");
    ctl.set_quota(JAIL_ID, quota)
        .expect("GpuCtl::set_quota(77)");
    let gpu = ctl
        .client_open(JAIL_ID, 0, 100, quota)
        .expect("GpuCtl::client_open(77)");
    drop(ctl);
    println!("PASS: client_open minted fd={} (control fd closed)", gpu.as_raw_fd());

    // 2. Lock down into Capsicum capability mode.
    enter_capsicum(gpu.as_raw_fd()).expect("enter_capsicum(gpu_fd)");
    println!("PASS: entered Capsicum cap_enter() + cap_ioctls_limit()");

    // 3. Verify ambient filesystem access is blocked with ECAPMODE.
    match std::fs::File::open("/dev/atrium-gpu0") {
        Err(e) if e.raw_os_error() == Some(libc::ECAPMODE) => {
            println!("PASS: open(/dev/atrium-gpu0) denied with ECAPMODE");
        }
        other => panic!("expected ECAPMODE opening /dev/atrium-gpu0 under Capsicum, got {other:?}"),
    }

    // 4. Query device capabilities: >= 64 GiB GPUVM + both Compute and GFX queue families.
    let caps = gpu.caps().expect("gpu.caps()");
    assert!(
        caps.va_size >= (64u64 << 30),
        "expected va_size >= 64 GiB, got {:#x}",
        caps.va_size
    );
    let has_gfx = caps.queue_families.iter().any(|q| q.engine == ENGINE_GFX);
    let has_compute = caps
        .queue_families
        .iter()
        .any(|q| q.engine == ENGINE_COMPUTE);
    assert!(has_gfx && has_compute, "expected both GFX and COMPUTE queue families, got {:?}", caps.queue_families);
    println!(
        "PASS: caps va_size={} GiB, queue_families={}",
        caps.va_size >> 30,
        caps.queue_families.len()
    );

    {
        // 5. Create VM and 4 syncobjs (2 in-deps, 2 out-deps).
        let vm = gpu.create_vm().expect("create_vm");
        let in1 = gpu.create_syncobj().expect("create_syncobj in1");
        let in2 = gpu.create_syncobj().expect("create_syncobj in2");
        let out1 = gpu.create_syncobj().expect("create_syncobj out1");
        let out2 = gpu.create_syncobj().expect("create_syncobj out2");

        // 6. Zero-copy MappedBo on CPU-visible VRAM BO and System BO.
        let vram_bo = vm
            .alloc(64 * 1024, BO_VRAM | BO_CPU_ACCESS)
            .expect("alloc CPU-visible VRAM BO");
        let sys_bo = vm
            .alloc(64 * 1024, BO_CPU_ACCESS)
            .expect("alloc System BO");

        let vram_pattern: Vec<u8> = (0..256u32).map(|i| (i ^ 0xA5) as u8).collect();
        let sys_pattern: Vec<u8> = (0..256u32).map(|i| (i ^ 0x5A) as u8).collect();
        {
            let mut m_vram = vram_bo.mmap(true).expect("vram_bo.mmap(true)");
            m_vram.as_mut_slice()[..256].copy_from_slice(&vram_pattern);
            let mut m_sys = sys_bo.mmap(true).expect("sys_bo.mmap(true)");
            m_sys.as_mut_slice()[..256].copy_from_slice(&sys_pattern);
        }
        {
            let ro_vram = vram_bo.mmap(false).expect("vram_bo.mmap(false)");
            assert_eq!(&ro_vram.as_slice()[..256], &vram_pattern[..], "VRAM MappedBo readback mismatch");
        }
        let mut rb_sys = vec![0u8; 256];
        sys_bo.read(0, &mut rb_sys).expect("sys_bo.read");
        assert_eq!(rb_sys, sys_pattern, "System MappedBo write vs bo.read mismatch");
        println!("PASS: zero-copy MappedBo verified on VRAM + System BOs");

        // 7. Submit a valid GFX12 compute NOP IB with 2 in-deps + 2 out-deps.
        let cmd_bo = vm
            .alloc_exec(4096, BO_VRAM | BO_CPU_ACCESS)
            .expect("alloc_exec cmd_bo");
        // PM4 type-3 compute NOP packet of 8 dwords total (header + 7 zero payload dwords).
        // Header: type=3 (3<<30), count=6 ((7-1)<<16), opcode=0x10 (NOP), shader_type=1 (compute bit 1).
        let nop_header: u32 = (3u32 << 30) | (6u32 << 16) | (0x10u32 << 8) | 0x2u32;
        let mut dwords = [0u32; 8];
        dwords[0] = nop_header;
        let cmd_bytes: Vec<u8> = dwords.iter().flat_map(|d| d.to_le_bytes()).collect();
        {
            let mut m_cmd = cmd_bo.mmap(true).expect("cmd_bo.mmap(true)");
            m_cmd.as_mut_slice()[..cmd_bytes.len()].copy_from_slice(&cmd_bytes);
        }

        in1.signal(1).expect("in1.signal(1)");
        in2.signal(2).expect("in2.signal(2)");
        vm.submit_multi(
            &cmd_bo,
            dwords.len() as u32,
            ENGINE_COMPUTE,
            false,
            &[(&in1, 1), (&in2, 2)],
            &[(&out1, 10), (&out2, 20)],
            0,
        )
        .expect("vm.submit_multi");
        out1.wait(10, 5000).expect("out1.wait(10)");
        out2.wait(20, 5000).expect("out2.wait(20)");
        println!("PASS: vm.submit_multi with 2 in-deps + 2 out-deps completed");

        // 8. BO_SEAL + BO_EXPORT_SHARE + BO_IMPORT_SHARE + BO_QUERY.
        let share_src = vm
            .alloc(4096, BO_VRAM | BO_CPU_ACCESS)
            .expect("alloc share_src");
        let share_magic = b"ATRIUM_R9700_V23_SHARE";
        {
            let mut m_share = share_src.mmap(true).expect("share_src.mmap(true)");
            m_share.as_mut_slice()[..share_magic.len()].copy_from_slice(share_magic);
        }
        share_src.seal(None).expect("share_src.seal(None)");
        match share_src.mmap(true) {
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => {}
            Err(e) => panic!("expected EACCES on writable mmap after seal, got {e}"),
            Ok(_) => panic!("expected EACCES on writable mmap after seal, got Ok"),
        }
        let src_info = share_src.query().expect("share_src.query()");
        assert_ne!(src_info.flags & BOQ_SEALED, 0, "expected BOQ_SEALED");
        assert_ne!(src_info.flags & BOQ_CPU_ACCESS, 0, "expected BOQ_CPU_ACCESS");

        let share_fd = share_src.export_share().expect("share_src.export_share");
        let imported_fd = gpu
            .import_share(share_fd.as_raw_fd())
            .expect("gpu.import_share");
        drop(share_fd);
        let imported_bo = vm
            .import_with_flags(imported_fd.into_raw_fd(), src_info.size, BIND_READONLY)
            .expect("vm.import_with_flags(BIND_READONLY)");
        let imp_info = imported_bo.query().expect("imported_bo.query()");
        assert_eq!(imp_info.size, src_info.size);
        assert_ne!(imp_info.flags & BOQ_IMPORTED, 0, "expected BOQ_IMPORTED");
        let ro_imp = imported_bo.mmap(false).expect("imported_bo.mmap(false)");
        assert_eq!(
            &ro_imp.as_slice()[..share_magic.len()],
            share_magic,
            "imported BO data mismatch"
        );
        println!("PASS: Bo::seal + Bo::export_share + Gpu::import_share verified");

        // 9. Query live usage under active allocations + active compute queue.
        let (used, limit) = gpu.query_usage().expect("gpu.query_usage live");
        assert!(used.vram_bytes > 0, "expected used.vram_bytes > 0");
        assert!(used.system_bytes > 0, "expected used.system_bytes > 0");
        assert!(used.max_queues >= 1, "expected used.max_queues >= 1, got {}", used.max_queues);
        assert_eq!(limit.vram_bytes, quota.vram_bytes);
        assert_eq!(limit.system_bytes, quota.system_bytes);
        assert_eq!(limit.max_queues, quota.max_queues);
        println!(
            "PASS: query_usage live vram={} sys={} queues={}",
            used.vram_bytes, used.system_bytes, used.max_queues
        );
    }

    // 10. Confirm clean release in usage counters.
    let (used_after, _) = gpu.query_usage().expect("gpu.query_usage after drop");
    assert_eq!(used_after.vram_bytes, 0, "leaked VRAM: {}", used_after.vram_bytes);
    assert_eq!(used_after.system_bytes, 0, "leaked system bytes: {}", used_after.system_bytes);
    assert_eq!(used_after.max_queues, 0, "leaked queues: {}", used_after.max_queues);
    println!("RDNA4_V23_SMOKE: ALL PASS");
}

#[cfg(not(target_os = "freebsd"))]
fn main() {
    eprintln!("rdna4_v23_smoke is FreeBSD-only");
    std::process::exit(1);
}
