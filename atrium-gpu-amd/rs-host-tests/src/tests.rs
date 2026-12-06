use crate::discovery::*;
use crate::fw::*;
use std::vec::Vec;

fn put16(v: &mut Vec<u8>, o: usize, x: u16) { v[o..o + 2].copy_from_slice(&x.to_le_bytes()); }
fn put32(v: &mut Vec<u8>, o: usize, x: u32) { v[o..o + 4].copy_from_slice(&x.to_le_bytes()); }

/// A firmware file: common header (major, minor), `extra` header bytes, payload.
fn fw_file(major: u16, minor: u16, extra: &[u32], payload: usize) -> Vec<u8> {
    let hlen = 32 + extra.len() * 4;
    let mut v = std::vec![0u8; hlen + payload];
    let n = v.len() as u32;
    put32(&mut v, 0, n);
    put32(&mut v, 4, hlen as u32);
    put16(&mut v, 8, major);
    put16(&mut v, 10, minor);
    put16(&mut v, 12, 12);
    put32(&mut v, 16, 0x1234);
    put32(&mut v, 20, payload as u32);
    put32(&mut v, 24, hlen as u32);
    for (i, x) in extra.iter().enumerate() { put32(&mut v, 32 + i * 4, *x); }
    v
}

#[test]
fn common_header_ok_and_ucode_region() {
    let f = fw_file(1, 0, &[], 64);
    let h = CommonHeader::parse(&f).unwrap();
    assert_eq!(h.ucode_version, 0x1234);
    let r = h.ucode(&f).unwrap();
    assert_eq!((r.offset, r.size), (32, 64));
    assert_eq!(r.bytes(&f).unwrap().len(), 64);
}

#[test]
fn common_header_rejects_bad_files() {
    assert_eq!(CommonHeader::parse(&[0u8; 10]), Err(FwError::Truncated));
    let mut f = fw_file(1, 0, &[], 16);
    put32(&mut f, 0, 999);
    assert_eq!(CommonHeader::parse(&f), Err(FwError::SizeMismatch));
    let mut f = fw_file(1, 0, &[], 16);
    put32(&mut f, 24, u32::MAX);
    assert_eq!(CommonHeader::parse(&f).unwrap().ucode(&f), Err(FwError::RegionOutOfBounds));
}

#[test]
fn rs64_parses_and_bounds() {
    // feature, ucode_size, ucode_off, data_size, data_off, start lo, start hi
    let f = fw_file(2, 0, &[7, 16, 60, 8, 76, 0x1000, 0x1], 32);
    let p = Rs64Fw::parse(&f).unwrap();
    assert_eq!(p.ucode, Region { offset: 60, size: 16 });
    assert_eq!(p.data, Region { offset: 76, size: 8 });
    assert_eq!(p.ucode_start_addr, 0x1_0000_1000);
    let bad = fw_file(2, 0, &[7, 16, 60, 8, 90, 0, 0], 32);
    assert_eq!(Rs64Fw::parse(&bad), Err(FwError::RegionOutOfBounds));
    assert!(matches!(Rs64Fw::parse(&fw_file(1, 0, &[0; 7], 8)), Err(FwError::UnknownVersion { .. })));
    // Header claims v2 but is too short for the v2 fields.
    assert_eq!(Rs64Fw::parse(&fw_file(2, 0, &[], 8)), Err(FwError::Truncated));
}

#[test]
fn mes_imu_sdma_parse() {
    let f = fw_file(1, 0, &[3, 8, 72, 4, 8, 80, 0, 0, 0, 0], 16);
    let m = MesFw::parse(&f).unwrap();
    assert_eq!((m.ucode.offset, m.data.offset), (72, 80));
    let f = fw_file(1, 0, &[8, 0, 8, 0], 16);
    let i = ImuFw::parse(&f).unwrap();
    assert_eq!((i.iram.offset, i.dram.offset), (48, 56));
    let f = fw_file(3, 0, &[1, 44, 4], 8);
    assert_eq!(SdmaFw::parse(&f).unwrap().ucode, Region { offset: 44, size: 4 });
}

#[test]
fn psp_v2_tables() {
    // v2.0: count=2, then (type, version, offset, size) x2, relative to the array.
    let f = fw_file(2, 0, &[2, 1, 0x10, 0, 8, 2, 0x20, 8, 8], 16);
    let p = PspFw::parse(&f).unwrap();
    assert_eq!(p.bins().len(), 2);
    assert_eq!(p.bins()[1].region, Region { offset: 68 + 8, size: 8 });
    // v2.1 with aux index.
    let f = fw_file(2, 1, &[1, 0, 5, 1, 0, 4], 4);
    let p = PspFw::parse(&f).unwrap();
    assert_eq!(p.aux_index, Some(0));
    // Count larger than the table.
    let f = fw_file(2, 0, &[1000], 4);
    assert_eq!(PspFw::parse(&f), Err(FwError::TooManyBins));
    let f = fw_file(2, 0, &[3, 1, 0, 0, 4], 4);
    assert_eq!(PspFw::parse(&f), Err(FwError::Truncated));
    // Real files: header_size covers only common + count; the table follows.
    let mut f = fw_file(2, 0, &[1, 7, 9, 0, 4], 4);
    put32(&mut f, 4, 36);
    let p = PspFw::parse(&f).unwrap();
    assert_eq!(p.bins()[0].fw_type, 7);
}

/// A discovery binary with one die and the given IPs (hw_id, inst, ver, bases).
fn disc(ips: &[(u16, u8, (u8, u8, u8), &[u32])]) -> Vec<u8> {
    let ip_off = 60usize;
    let die_off = ip_off + 80;
    let mut v = std::vec![0u8; die_off + 4];
    put16(&mut v, die_off, 0);
    put16(&mut v, die_off + 2, ips.len() as u16);
    for (hw, inst, (ma, mi, rv), bases) in ips {
        let o = v.len();
        v.resize(o + 8 + bases.len() * 4, 0);
        put16(&mut v, o, *hw);
        v[o + 2] = *inst;
        v[o + 3] = bases.len() as u8;
        v[o + 4] = *ma; v[o + 5] = *mi; v[o + 6] = *rv;
        for (i, b) in bases.iter().enumerate() { put32(&mut v, o + 8 + i * 4, *b); }
    }
    let ip_size = v.len() - ip_off;
    put32(&mut v, ip_off, IP_DISCOVERY_SIGNATURE);
    put16(&mut v, ip_off + 4, 3);
    put16(&mut v, ip_off + 6, ip_size as u16);
    put16(&mut v, ip_off + 12, 1);
    put16(&mut v, ip_off + 14 + 2, die_off as u16);
    let ipck = checksum(&v[ip_off..]);
    put32(&mut v, 0, BINARY_SIGNATURE);
    put16(&mut v, 4, 1);
    let n = v.len() as u16;
    put16(&mut v, 10, n);
    put16(&mut v, 12, ip_off as u16);
    put16(&mut v, 14, ipck);
    put16(&mut v, 16, ip_size as u16);
    let bck = checksum(&v[10..]);
    put16(&mut v, 8, bck);
    v
}

#[test]
fn discovery_walks_ips() {
    let b = disc(&[(hwid::GC, 0, (12, 0, 1), &[0x1260, 0xa000]), (hwid::MP0, 0, (14, 0, 3), &[0x16000])]);
    let d = Discovery::parse(&b).unwrap();
    let gc = d.find(hwid::GC, 0).unwrap().unwrap();
    assert_eq!((gc.major, gc.minor, gc.revision), (12, 0, 1));
    assert_eq!(gc.bases(), &[0x1260, 0xa000]);
    let psp = d.find(hwid::MP0, 0).unwrap().unwrap();
    assert_eq!(psp.bases(), &[0x16000]);
    assert_eq!(d.find(hwid::DMU, 0).unwrap(), None);
}

#[test]
fn discovery_rejects_corruption() {
    let b = disc(&[(hwid::GC, 0, (12, 0, 1), &[0x1260])]);
    let mut c = b.clone(); c[0] ^= 1;
    assert!(matches!(Discovery::parse(&c), Err(DiscoveryError::BadBinarySignature(_))));
    let mut c = b.clone(); let n = c.len(); c[n - 1] ^= 1;
    assert!(matches!(Discovery::parse(&c), Err(DiscoveryError::BadBinaryChecksum { .. })));
    // Every truncation is an error, never a panic.
    for n in 0..b.len() {
        let _ = Discovery::parse(&b[..n]).and_then(|d| d.for_each_ip(|_| {}));
    }
}

#[test]
fn no_panic_on_any_single_byte_corruption() {
    let b = disc(&[(hwid::GC, 0, (12, 0, 1), &[0x1260, 1, 2]), (hwid::OSSSYS, 0, (7, 0, 0), &[0x40])]);
    for i in 0..b.len() {
        for x in [0x00u8, 0xff, 0x7f, 0x80] {
            let mut c = b.clone(); c[i] = x;
            // Fix up the binary checksum so the walk itself is exercised.
            let ck = checksum(&c[10..]); c[8..10].copy_from_slice(&ck.to_le_bytes());
            let _ = Discovery::parse(&c).and_then(|d| d.for_each_ip(|_| {}));
        }
    }
    let f = fw_file(2, 0, &[2, 1, 0x10, 0, 8, 2, 0x20, 8, 8], 16);
    for i in 0..f.len() {
        for x in [0x00u8, 0xff, 0x80] {
            let mut c = f.clone(); c[i] = x;
            let _ = PspFw::parse(&c);
            let _ = Rs64Fw::parse(&c);
            let _ = MesFw::parse(&c);
            let _ = ImuFw::parse(&c);
            let _ = SdmaFw::parse(&c);
        }
    }
}

/// Golden: the R9700's (Navi48) discovery table, read from the top of VRAM by
/// atrium-gpu-probe under Atrium on bare metal, 2026-11-12. Real bytes, so it
/// catches constants that a synthetic fixture would share with the parser
/// (the "IPIP"/"IPDS" signature bug).
#[test]
fn r9700_golden_discovery() {
    let b = include_bytes!("../data/r9700-discovery.bin");
    let d = Discovery::parse(b).unwrap();
    assert_eq!((d.version_major, d.version_minor, d.ip_version, d.num_dies), (1, 3, 3, 1));
    let v = |id, inst| {
        let ip = d.find(id, inst).unwrap().unwrap_or_else(|| panic!("hw {id} inst {inst} missing"));
        (ip.major, ip.minor, ip.revision)
    };
    assert_eq!(v(hwid::GC, 0), (12, 0, 1));
    assert_eq!(v(hwid::MP0, 0), (14, 0, 3));
    assert_eq!(v(hwid::MP1, 0), (14, 0, 3));
    assert_eq!(v(hwid::SDMA0, 0), (7, 0, 1));
    assert_eq!(v(hwid::SDMA1, 0), (7, 0, 1));
    assert_eq!(v(hwid::MMHUB, 0), (4, 1, 0));
    assert_eq!(v(hwid::OSSSYS, 0), (7, 0, 0));
    assert_eq!(v(hwid::HDP, 0), (7, 0, 0));
    assert_eq!(v(hwid::NBIF, 0), (6, 3, 1));
    assert_eq!(v(hwid::VCN, 0), (5, 0, 0));
    assert_eq!(v(hwid::DMU, 0), (4, 1, 0));
    assert_eq!(d.find(hwid::GC, 0).unwrap().unwrap().bases(), &[0x1260, 0xa000, 0x1c000, 0x2402c00]);
    assert_eq!(d.find(hwid::MP0, 0).unwrap().unwrap().bases()[0], 0x16000);
    let mut n = 0;
    d.for_each_ip(|_| n += 1).unwrap();
    assert_eq!(n, 46);
    let mut umc = 0;
    d.for_each_ip(|ip| if ip.hw_id == hwid::UMC { umc += 1 }).unwrap();
    assert_eq!(umc, 8);
}

/// The driver's view of the real R9700 table (what identify.c gets).
#[test]
fn r9700_ipinfo() {
    use crate::ipinfo::*;
    let b = include_bytes!("../data/r9700-discovery.bin");
    let mut i = IpInfo::default();
    assert_eq!(fill(b, &mut i), 0);
    assert_eq!(i.nips, 46);
    assert_eq!((i.gc.present, i.gc.major, i.gc.minor, i.gc.rev), (1, 12, 0, 1));
    assert_eq!(&i.gc.base[..i.gc.nbase as usize], &[0x1260, 0xa000, 0x1c000, 0x2402c00]);
    assert_eq!((i.mp0.major, i.mp0.minor, i.mp0.rev), (14, 0, 3));
    assert_eq!(i.mp0.base[0], 0x16000);
    assert_eq!(i.mp1.base[1], 0x16200);
    assert_eq!((i.dmu.major, i.dmu.minor, i.dmu.rev), (4, 1, 0));
    assert_eq!(i.dmu.base[2] * 4, 0x34c0 * 4);
    assert_eq!((i.vcn.major, i.osssys.major, i.nbif.minor), (5, 7, 3));
    // Corruption is an error code with a zeroed result, never a panic.
    let mut c = b.to_vec();
    c[0x40] ^= 0xff;
    assert!(fill(&c, &mut i) < 0);
    assert_eq!(i, IpInfo::default());
    for n in 0..b.len() {
        let _ = fill(&b[..n], &mut i);
    }
}

/// A PSP v2.0 file whose sub-binaries are `types`, each 8 bytes, in that order.
fn psp_file(types: &[u32]) -> Vec<u8> {
    let mut extra = std::vec![types.len() as u32];
    for (i, t) in types.iter().enumerate() {
        extra.extend_from_slice(&[*t, 0x100 + i as u32, (i * 8) as u32, 8]);
    }
    let mut f = fw_file(2, 0, &extra, types.len() * 8);
    put32(&mut f, 4, 36); // real layout: header covers common + count only
    f
}

#[test]
fn psp_plan_orders_and_checks() {
    use crate::psp_plan::*;
    let mut s = [Step::default(); MAX_STEPS];
    // File order (SOS first, as in psp_14_0_3_sos.bin) is not load order.
    let f = psp_file(&[ty::SOS, ty::SYS_DRV, ty::KDB, ty::TOC, ty::SPL, ty::SOC_DRV, ty::INTF_DRV,
        ty::DBG_DRV, ty::RAS_DRV, ty::IPKEYMGR_DRV]);
    let n = plan(&f, &mut s).unwrap();
    let cmds: Vec<u32> = s[..n].iter().map(|x| x.cmd).collect();
    assert_eq!(cmds, [bl::LOAD_KEY_DATABASE, bl::LOAD_TOS_SPL_TABLE, bl::LOAD_SYSDRV, bl::LOAD_SOCDRV,
        bl::LOAD_INTFDRV, bl::LOAD_DBGDRV, bl::LOAD_RASDRV, bl::LOAD_IPKEYMGRDRV, bl::LOAD_SOSDRV]);
    // Regions point at each piece's own bytes.
    let base = 32 + 4 + 16 * 10; // ucode array follows the table
    assert_eq!((s[0].fw_type, s[0].offset, s[0].size), (ty::KDB, base as u32 + 16, 8));
    assert_eq!((s[8].fw_type, s[8].offset), (ty::SOS, base as u32));
    // SYS_DRV and SOS are required; duplicates are refused.
    assert_eq!(plan(&psp_file(&[ty::SOS, ty::KDB]), &mut s), Err(PlanError::Missing(ty::SYS_DRV)));
    assert_eq!(plan(&psp_file(&[ty::SYS_DRV]), &mut s), Err(PlanError::Missing(ty::SOS)));
    assert_eq!(plan(&psp_file(&[ty::SOS, ty::SYS_DRV, ty::SOS]), &mut s), Err(PlanError::Duplicate(ty::SOS)));
    // TOC is not a bootloader step but can be looked up.
    assert_eq!(find(&f, ty::TOC).unwrap(), Some((base as u32 + 24, 8)));
    assert_eq!(find(&f, ty::RL).unwrap(), None);
    // Every truncation is an error, never a panic.
    for n in 0..f.len() {
        let _ = plan(&f[..n], &mut s);
        let _ = find(&f[..n], ty::TOC);
    }
}

/// An RLC v2.2 file: RLC_G in the main array, then SRM list, IRAM, DRAM.
fn rlc_v22() -> Vec<u8> {
    // v2.0 fields (18) + v2.1 (13) + v2.2 (4) = 35 dwords after the common header.
    let mut extra = [0u32; 35];
    let h = 32 + 35 * 4; // 172, as gc_12_0_1_rlc.bin
    let (g, srm, iram, dram) = (h as u32, h as u32 + 16, h as u32 + 24, h as u32 + 40);
    // v2.1 at dword 18: direct_len, cntl{ver,feat,size,off}, gpm{..}, srm{ver,feat,size,off}
    extra[18 + 11] = 8; // srm size
    extra[18 + 12] = srm;
    extra[31] = 16; // iram size
    extra[32] = iram;
    extra[33] = 8; // dram size
    extra[34] = dram;
    let mut f = fw_file(2, 2, &extra, 48);
    put32(&mut f, 20, 16); // RLC_G size
    let _ = g;
    f
}

#[test]
fn rlc_v22_regions() {
    let f = rlc_v22();
    let r = RlcFw::parse(&f).unwrap();
    assert_eq!(r.rlc_g, Region { offset: 172, size: 16 });
    assert_eq!(r.srl_srm, Region { offset: 188, size: 8 });
    assert_eq!(r.srl_gpm.size, 0);
    assert_eq!(r.iram, Region { offset: 196, size: 16 });
    assert_eq!(r.dram, Region { offset: 212, size: 8 });
    // Unknown minor versions and out-of-file regions are refused.
    let mut bad = f.clone();
    put16(&mut bad, 10, 6);
    assert!(matches!(RlcFw::parse(&bad), Err(FwError::UnknownVersion { .. })));
    let mut bad = f.clone();
    put32(&mut bad, 32 + 33 * 4, 0x10000);
    assert_eq!(RlcFw::parse(&bad), Err(FwError::RegionOutOfBounds));
    for n in 0..f.len() {
        let _ = RlcFw::parse(&f[..n]);
    }
}

#[test]
fn ip_fw_plan_order() {
    use crate::ip_fw::*;
    let smu = fw_file(2, 0, &[0x20000, 0, 0], 32);
    let sdma = fw_file(3, 0, &[1, 44, 4], 8);
    let rs64 = |p| fw_file(2, 0, &[1, 8, 60, 8, 68, 0, 0], p);
    let (pfp, me, mec) = (rs64(16), rs64(16), rs64(16));
    let mes = fw_file(1, 0, &[3, 8, 72, 4, 8, 80, 0, 0, 0, 0], 16);
    let imu = fw_file(1, 0, &[8, 0, 8, 0], 16);
    let rlc = rlc_v22();
    let files: [&[u8]; file::COUNT] = [&smu, &sdma, &pfp, &me, &mec, &mes, &imu, &rlc];
    let mut it = [Item::default(); MAX_ITEMS];
    let n = plan(&files, &mut it).unwrap();
    let types: Vec<u32> = it[..n].iter().map(|x| x.fw_type).collect();
    assert_eq!(types, [ty::SMU, ty::SDMA_UCODE_TH0, ty::RS64_PFP, ty::RS64_ME, ty::RS64_MEC,
        ty::RS64_PFP_P0_STACK, ty::RS64_ME_P0_STACK, ty::RS64_MEC_P0_STACK, ty::RS64_MEC_P1_STACK,
        ty::CP_MES, ty::MES_STACK, ty::CP_MES_KIQ, ty::MES_KIQ_STACK, ty::IMU_I, ty::IMU_D,
        ty::RLC_RESTORE_LIST_SRM_MEM, ty::RLC_IRAM, ty::RLC_DRAM_BOOT, ty::RLC_G]);
    assert_eq!(it[n - 1], Item { file: file::RLC, fw_type: ty::RLC_G, offset: 172, size: 16 });
    assert_eq!((it[5].file, it[5].offset, it[5].size), (file::PFP, 68, 8));
    // A refused file is named.
    let files: [&[u8]; file::COUNT] = [&smu, &sdma, &pfp, &me, &mec, &mes, &imu, &rlc[..100]];
    assert!(matches!(plan(&files, &mut it), Err(PlanError::Fw(file::RLC, _))));
}

/// With AMDGPU_FW_DIR pointing at linux-firmware's amdgpu/ (or a copy of the
/// R9700's files), plan the real gc_12_0_1 / sdma_7_0_1 / smu_14_0_3 set.
#[test]
fn ip_fw_plan_real_files() {
    use crate::ip_fw::*;
    let Ok(dir) = std::env::var("AMDGPU_FW_DIR") else { return };
    let names = ["smu_14_0_3.bin", "sdma_7_0_1.bin", "gc_12_0_1_pfp.bin", "gc_12_0_1_me.bin",
        "gc_12_0_1_mec.bin", "gc_12_0_1_uni_mes.bin", "gc_12_0_1_imu.bin", "gc_12_0_1_rlc.bin"];
    let data: Vec<Vec<u8>> = names.iter().map(|n| std::fs::read(std::format!("{dir}/{n}")).unwrap()).collect();
    let files: [&[u8]; file::COUNT] = core::array::from_fn(|i| data[i].as_slice());
    let mut it = [Item::default(); MAX_ITEMS];
    let n = plan(&files, &mut it).unwrap();
    for x in &it[..n] {
        std::println!("{:>2} type {:>3} off {:>6} size {:>6}", x.file, x.fw_type, x.offset, x.size);
    }
    assert_eq!(n, 20);
    assert_eq!(it[0], Item { file: file::SMU, fw_type: ty::SMU, offset: 256, size: 327168 });
    assert_eq!(it[n - 1], Item { file: file::RLC, fw_type: ty::RLC_G, offset: 256, size: 25088 });
}

#[test]
fn smu_metrics_parse_and_reject() {
    use crate::power::{self, throttle, Field};
    use crate::smu_metrics::*;
    let mut b = std::vec![0u8; 260];
    let p16 = |b: &mut Vec<u8>, o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    p16(&mut b, 44, 2450); // gfxclk_target
    p16(&mut b, 46, 2410); // gfxclk_preds
    p16(&mut b, 48, 2400); // gfxclk
    put32(&mut b, 104, 77); // counter
    p16(&mut b, 140, 31); // edge
    p16(&mut b, 142, 35); // hotspot
    p16(&mut b, 148, 40); // mem
    p16(&mut b, 136, 30); // socket W
    p16(&mut b, 68, 300); // limit W
    p16(&mut b, 170, 900); // fan rpm
    b[168] = 25;
    let t = parse(&b, 0x2e).unwrap();
    assert_eq!((t.sample, t.edge_c, t.hotspot_c, t.mem_c, t.vr_c), (77, 31, 35, 40, power::UNKNOWN));
    assert_eq!((t.fan_rpm, t.fan_pct, t.gfx_target_mhz, t.gfx_preds_mhz, t.gfx_mhz, t.power_limit_w), (900, 25, 2450, 2410, 2400, 300));
    assert!(!power::idle_suspicious(&t));
    // An interface version without a known layout is refused outright.
    assert_eq!(parse(&b, 0x34), Err(MetricsError::Unsupported));
    assert_eq!(len(0x34), None);
    // Implausible values are refused, never reported.
    let mut z = b.clone();
    p16(&mut z, 140, 0);
    assert_eq!(parse(&z, 0x2e), Err(MetricsError::Implausible(Field::Edge)));
    let mut z = b.clone();
    p16(&mut z, 142, 20); // hotspot below edge
    assert_eq!(parse(&z, 0x2e), Err(MetricsError::Implausible(Field::Hotspot)));
    let mut z = b.clone();
    z[172] = 101;
    assert!(parse(&z, 0x2e).is_err());
    let mut z = b.clone();
    p16(&mut z, 124, 101);
    assert_eq!(parse(&z, 0x2e), Err(MetricsError::Implausible(Field::Busy)));
    assert_eq!(parse(&b[..100], 0x2e), Err(MetricsError::Short));
    // Throttler ids map to neutral classes.
    let mut z = b.clone();
    z[172 + 1] = 50; // hotspot
    z[172 + 14] = 90; // PPT0
    let t = parse(&z, 0x2e).unwrap();
    assert_eq!(t.throttle, throttle::THERMAL | throttle::POWER);
    assert_eq!(t.vendor_throttle, (1 << 1) | (1 << 14));
}

/// The R9700's own table (SMU 14.0.3, driver interface 0x33), read
/// 2026-11-12 while it sat at its power limit with no work queued; serial
/// number bytes zeroed.
#[test]
fn smu_metrics_r9700_if33_hot_idle() {
    use crate::power::{self, throttle};
    use crate::smu_metrics::*;
    let b = include_bytes!("../data/smu14_if33_r9700_hot.bin");
    let t = parse(b, 0x33).unwrap();
    assert_eq!((t.edge_c, t.hotspot_c, t.mem_c, t.vr_c), (56, 98, 59, 71));
    assert_eq!((t.power_w, t.board_power_w, t.power_limit_w), (299, 299, 300));
    assert_eq!((t.fan_rpm, t.fan_pct, t.gfx_busy_pct), (3470, 73, 100));
    assert_eq!((t.gfx_target_mhz, t.gfx_preds_mhz, t.gfx_mhz, t.mem_mhz), (3207, 3191, 3191, 192));
    assert_eq!(t.throttle, throttle::THERMAL | throttle::POWER);
    // Exactly the state the idle check exists for.
    assert!(power::idle_suspicious(&t));
}

#[test]
fn power_plan_only_lowers() {
    use crate::power::*;
    let l = Limits { cap_min_w: 150, cap_default_w: 300, gfx_max_mhz: 3200 };
    // No grant: defaults. A grant above default is clamped down, below the
    // minimum clamped up.
    assert_eq!(plan(5, 0, &l), defaults(&l));
    assert_eq!(plan(5, 450, &l).cap_w, 300);
    assert_eq!(plan(5, 40, &l).cap_w, 150);
    assert_eq!(plan(5, 220, &l).cap_w, 220);
    let p = plan(0, 0, &l);
    assert_eq!((p.gfx_soft_max_mhz, p.profile), (2240, Profile::PowerSaving));
    let perf = plan(10, 0, &l);
    assert_eq!((perf.idle, perf.profile), (Idle::HeldWhileQueued, Profile::Active3dCompute));
    assert_eq!(defaults(&l).profile, Profile::Default);
    assert_eq!(workload_mask_smu14(Profile::Default), 0x01);
    assert_eq!(workload_mask_smu14(Profile::PowerSaving), 0x04);
    assert_eq!(workload_mask_smu14(Profile::Active3dCompute), 0x20);
    assert_eq!(clamp_gfxoff_delay_ms(0), 0);
    assert_eq!(clamp_gfxoff_delay_ms(250), GFXOFF_DELAY_DEFAULT_MS);
    assert_eq!(clamp_gfxoff_delay_ms(5000), GFXOFF_DELAY_MAX_MS);
    assert_eq!(clamp_syncobj_spin_us(-10), 0);
    assert_eq!(clamp_syncobj_spin_us(0), 0);
    assert_eq!(clamp_syncobj_spin_us(250), SYNCOBJ_SPIN_DEFAULT_US);
    assert_eq!(clamp_syncobj_spin_us(5000), SYNCOBJ_SPIN_MAX_US);
    assert_eq!(clamp_soft_min_mhz(0, 400, 3100), 0);
    assert_eq!(clamp_soft_min_mhz(100, 400, 3100), 400);
    assert_eq!(clamp_soft_min_mhz(2500, 400, 3100), 2500);
    assert_eq!(clamp_soft_min_mhz(5000, 400, 3100), 3100);
    assert_eq!(clamp_soft_min_mhz(500, 800, 400), 0);
    for posture in 0..=10 {
        for grant in [0, 1, 150, 299, 300, 301, 5000] {
            let v = plan(posture, grant, &l);
            assert!(v.cap_w <= l.cap_default_w && v.cap_w >= l.cap_min_w);
            assert!(v.gfx_soft_max_mhz <= l.gfx_max_mhz);
        }
    }
    // A bogus envelope (min above default) never yields a raise.
    let bad = Limits { cap_min_w: 400, cap_default_w: 300, gfx_max_mhz: 3200 };
    assert_eq!(plan(5, 0, &bad).cap_w, 300);
    // Rate limit and hysteresis; restoring the default is never delayed.
    assert!(!cap_change(250, 252, 5000, &l));
    assert!(!cap_change(250, 200, 10, &l));
    assert!(cap_change(250, 200, 1000, &l));
    assert!(cap_change(200, 300, 0, &l));
}

/// The RS64 start addresses stage 4c programs, from the real R9700 files.
#[test]
fn rs64_start_real_files() {
    let Ok(dir) = std::env::var("AMDGPU_FW_DIR") else { return };
    for n in ["gc_12_0_1_pfp.bin", "gc_12_0_1_me.bin", "gc_12_0_1_mec.bin"] {
        let b = std::fs::read(std::path::Path::new(&dir).join(n)).unwrap();
        let f = Rs64Fw::parse(&b).unwrap();
        std::println!("{n}: ucode_start_addr {:#x}", f.ucode_start_addr);
        assert_eq!(f.ucode_start_addr & 3, 0, "{n}: start not dword aligned");
    }
}

#[test]
fn mes_start_real_file() {
    let Ok(dir) = std::env::var("AMDGPU_FW_DIR") else { return };
    let b = std::fs::read(std::path::Path::new(&dir).join("gc_12_0_1_uni_mes.bin")).unwrap();
    let f = MesFw::parse(&b).unwrap();
    std::println!("uni_mes: ucode_start_addr {:#x}, data_start_addr {:#x}", f.ucode_start_addr, f.data_start_addr);
    assert_eq!(f.ucode_start_addr & 3, 0, "start not dword aligned");
    assert!(f.ucode.size > 0);
}
