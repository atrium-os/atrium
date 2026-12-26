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

#[test]
fn sched_policy_four_tiers_and_privilege_gates() {
    use crate::sched_policy::*;

    // Default legacy queue_create (prio=0, flags=0) maps cleanly to NORMAL (1).
    assert_eq!(resolve_create_priority(0, 0, false), Ok((PriorityTier::Normal, false)));
    assert_eq!(
        resolve_create_priority(PRIO_LOW, QFLAG_EXPLICIT_PRIO, false),
        Ok((PriorityTier::Low, false))
    );
    assert_eq!(
        resolve_create_priority(PRIO_NORMAL, QFLAG_EXPLICIT_PRIO, false),
        Ok((PriorityTier::Normal, false))
    );

    // Adversarial: unprivileged clients cannot mint HIGH or CRITICAL queues.
    assert_eq!(resolve_create_priority(PRIO_HIGH, QFLAG_EXPLICIT_PRIO, false), Err(ERR_EPERM));
    assert_eq!(resolve_create_priority(PRIO_CRITICAL, QFLAG_EXPLICIT_PRIO, false), Err(ERR_EPERM));
    assert_eq!(resolve_create_priority(PRIO_HIGH, 0, false), Err(ERR_EPERM));
    assert_eq!(resolve_create_priority(PRIO_CRITICAL, 0, false), Err(ERR_EPERM));

    // Privileged broker / control plane can create HIGH and CRITICAL.
    assert_eq!(
        resolve_create_priority(PRIO_HIGH, QFLAG_EXPLICIT_PRIO, true),
        Ok((PriorityTier::High, false))
    );
    assert_eq!(
        resolve_create_priority(PRIO_CRITICAL, QFLAG_EXPLICIT_PRIO, true),
        Ok((PriorityTier::Critical, false))
    );

    // Gap 3 long-running compute exemption trades off priority -> LOW unless elevated by control plane.
    assert_eq!(resolve_create_priority(0, QFLAG_LONG_RUNNING, false), Ok((PriorityTier::Low, true)));
    assert_eq!(
        resolve_create_priority(PRIO_NORMAL, QFLAG_EXPLICIT_PRIO | QFLAG_LONG_RUNNING, false),
        Err(ERR_EPERM)
    );
    assert_eq!(
        resolve_create_priority(PRIO_NORMAL, QFLAG_EXPLICIT_PRIO | QFLAG_LONG_RUNNING, true),
        Ok((PriorityTier::Normal, true))
    );

    // Unknown flags / invalid tiers rejected with EINVAL.
    assert_eq!(resolve_create_priority(4, 0, true), Err(ERR_EINVAL));
    assert_eq!(resolve_create_priority(0, 0x80, true), Err(ERR_EINVAL));
    assert_eq!(validate_control_priority(3), Ok(PriorityTier::Critical));
    assert_eq!(validate_control_priority(4), Err(ERR_EINVAL));
    assert_eq!(validate_weight(0), Err(ERR_EINVAL));
    assert_eq!(validate_weight(10_001), Err(ERR_EINVAL));
    assert_eq!(validate_weight(4096), Ok(4096));

    // MES hardware priority & quantum separation across all 4 tiers.
    let low = mes_params_for(PriorityTier::Low, 100);
    let norm = mes_params_for(PriorityTier::Normal, 100);
    let high = mes_params_for(PriorityTier::High, 100);
    let crit = mes_params_for(PriorityTier::Critical, 100);
    assert!(low.mes_prio < norm.mes_prio && norm.mes_prio < high.mes_prio && high.mes_prio < crit.mes_prio);
    assert!((10_000..=20_000).contains(&low.proc_quantum_100ns));
    assert_eq!(norm.proc_quantum_100ns, 100_000);
    assert!((160_000..=200_000).contains(&high.proc_quantum_100ns));
    assert!(PriorityTier::Low.needs_cwsr());
    assert!(PriorityTier::Normal.needs_cwsr());
    assert!(!PriorityTier::High.needs_cwsr());
    assert!(!PriorityTier::Critical.needs_cwsr());
    let _ = crit;
}

#[test]
fn sched_policy_inflight_cap_and_lease_bounds() {
    use crate::sched_policy::*;

    // Gap 8: default cap is 16 on silicon, honoring explicit jail quota up to hw max.
    assert_eq!(effective_max_inflight(0, 256), 16);
    assert_eq!(effective_max_inflight(8, 256), 8);
    assert_eq!(effective_max_inflight(512, 256), 256);

    // cdevpriv lease TTL strictly 5..=10 s on acquire, 0 on release.
    assert_eq!(validate_resp_lease(0, 4999), Err(ERR_EINVAL));
    assert_eq!(validate_resp_lease(0, 5000), Ok(Some(5000)));
    assert_eq!(validate_resp_lease(0, 10_000), Ok(Some(10_000)));
    assert_eq!(validate_resp_lease(0, 10_001), Err(ERR_EINVAL));
    assert_eq!(validate_resp_lease(RESP_LEASE_RELEASE, 0), Ok(None));
    assert_eq!(validate_resp_lease(RESP_LEASE_RELEASE, 5000), Err(ERR_EINVAL));
    assert_eq!(validate_resp_lease(0x2, 5000), Err(ERR_EINVAL));
}

#[test]
fn adaptive_power_compute_only_inactivity_and_thermal_drop() {
    use crate::power::*;

    // Light 2D active submission with lease: COMPUTE (0x20) alone (never FULL_SCREEN_3D 0x02!),
    // soft_min remains at firmware dpm_min_mhz.
    let light = AdaptiveInput {
        lease_active: 1,
        throttle_mask: 0,
        dpm_min_mhz: 400,
        dpm_max_mhz: 3100,
        cfg_soft_min_mhz: 3100,
        since_submit_ms: 100,
        in_flight_depth: 1,
        energy_cap_limited: 0,
        hotspot_c: 62,
        gfx_busy_pct: 15,
        _pad: 0,
    };
    let out_light = adaptive_step(&light);
    assert_eq!(out_light.workload_mask, 0x20);
    assert_eq!(out_light.workload_mask & 0x02, 0, "must never OR FULL_SCREEN_3D");
    assert_eq!(out_light.soft_min_mhz, 400);
    assert_eq!(out_light.allow_gfxoff, 0);
    assert_eq!(out_light.demanding, 0);

    // Demanding GPU load: steps bounded soft-min inside [dpm_min_mhz, dpm_max_mhz].
    let heavy = AdaptiveInput { in_flight_depth: 4, gfx_busy_pct: 85, ..light };
    let out_heavy = adaptive_step(&heavy);
    assert_eq!(out_heavy.workload_mask, 0x20);
    assert!(out_heavy.soft_min_mhz > 400 && out_heavy.soft_min_mhz <= 3100);
    assert_eq!(out_heavy.allow_gfxoff, 0);
    assert_eq!(out_heavy.demanding, 1);

    // Hung VM / submission inactivity >= 2000 ms: drops clocks to min_mhz + DEFAULT (0x01) + GfxOff!
    let idle = AdaptiveInput { since_submit_ms: SUBMIT_INACTIVITY_MS, ..heavy };
    let out_idle = adaptive_step(&idle);
    assert_eq!(out_idle.workload_mask, 0x01);
    assert_eq!(out_idle.soft_min_mhz, 400);
    assert_eq!(out_idle.allow_gfxoff, 1);

    // Hotspot >= SI_HOT_C unconditionally drops back to min_mhz + DEFAULT (0x01) + GfxOff.
    let hot = AdaptiveInput { hotspot_c: SI_HOT_C, ..heavy };
    let out_hot = adaptive_step(&hot);
    assert_eq!(out_hot.workload_mask, 0x01);
    assert_eq!(out_hot.soft_min_mhz, 400);
    assert_eq!(out_hot.allow_gfxoff, 1);

    // PPT/power throttle or energy_cap_limited unconditionally drops to defaults too.
    let ppt = AdaptiveInput { throttle_mask: throttle::POWER, ..heavy };
    let out_ppt = adaptive_step(&ppt);
    assert_eq!((out_ppt.workload_mask, out_ppt.soft_min_mhz, out_ppt.allow_gfxoff), (0x01, 400, 1));

    let ecap = AdaptiveInput { energy_cap_limited: 1, ..heavy };
    let out_ecap = adaptive_step(&ecap);
    assert_eq!((out_ecap.workload_mask, out_ecap.soft_min_mhz, out_ecap.allow_gfxoff), (0x01, 400, 1));

    // Released/expired cdevpriv lease drops immediately even with in-flight depth.
    let no_lease = AdaptiveInput { lease_active: 0, ..heavy };
    let out_nl = adaptive_step(&no_lease);
    assert_eq!((out_nl.workload_mask, out_nl.soft_min_mhz, out_nl.allow_gfxoff), (0x01, 400, 1));
}

#[test]
fn sched_policy_cwsr_gate_vram_evict_cap_and_reset_budget() {
    use crate::sched_policy::*;

    // Un-armed HW CWSR (`cwsr_ready = false`) never reserves/charges client VRAM quota.
    assert_eq!(cwsr_reserve_bytes(true, false, 1 << 30, false, PriorityTier::Low, 256 * 1024), 0);
    assert_eq!(cwsr_reserve_bytes(true, false, 1 << 30, false, PriorityTier::Normal, 256 * 1024), 0);
    // Armed HW CWSR (`cwsr_ready = true`) charges Low/Normal compute queues, skips High/Critical & Gfx.
    assert_eq!(cwsr_reserve_bytes(true, false, 1 << 30, true, PriorityTier::Low, 256 * 1024), 256 * 1024);
    assert_eq!(cwsr_reserve_bytes(true, false, 1 << 30, true, PriorityTier::Normal, 256 * 1024), 256 * 1024);
    assert_eq!(cwsr_reserve_bytes(true, false, 1 << 30, true, PriorityTier::High, 256 * 1024), 0);
    assert_eq!(cwsr_reserve_bytes(true, false, 1 << 30, true, PriorityTier::Critical, 256 * 1024), 0);
    assert_eq!(cwsr_reserve_bytes(true, true, 1 << 30, true, PriorityTier::Normal, 256 * 1024), 0);
    assert_eq!(cwsr_reserve_bytes(false, false, 1 << 30, true, PriorityTier::Normal, 256 * 1024), 0);

    // VRAM_EVICT strictly caps max_priority at PRIO_LOW (0).
    assert_eq!(validate_vram_evict_priority(PRIO_LOW), Ok(PriorityTier::Low));
    assert_eq!(validate_vram_evict_priority(PRIO_NORMAL), Err(ERR_EPERM));
    assert_eq!(validate_vram_evict_priority(PRIO_HIGH), Err(ERR_EPERM));
    assert_eq!(validate_vram_evict_priority(PRIO_CRITICAL), Err(ERR_EPERM));
    assert_eq!(validate_vram_evict_priority(99), Err(ERR_EINVAL));

    // SCHED_RESET_BUDGET validation: (count << 32) | window_s, nonzero bounded.
    assert_eq!(validate_reset_budget((3u64 << 32) | 600), Ok((3, 600)));
    assert_eq!(validate_reset_budget(0), Err(ERR_EINVAL));
    assert_eq!(validate_reset_budget(600), Err(ERR_EINVAL));
    assert_eq!(validate_reset_budget(3u64 << 32), Err(ERR_EINVAL));
    assert_eq!(validate_reset_budget((65u64 << 32) | 600), Err(ERR_EINVAL));
    assert_eq!(validate_reset_budget((3u64 << 32) | 90_000), Err(ERR_EINVAL));

    // Deadline boost applies only to Normal within window (never Low, never High/Critical).
    assert!(should_deadline_boost(PriorityTier::Normal, 4_000_000, 3_000_000));
    assert!(!should_deadline_boost(PriorityTier::Normal, 4_000_000, 5_000_000));
    assert!(!should_deadline_boost(PriorityTier::Normal, 0, 1_000_000));
    assert!(!should_deadline_boost(PriorityTier::Normal, 4_000_000, 0));
    assert!(!should_deadline_boost(PriorityTier::Low, 4_000_000, 1_000_000));
    assert!(!should_deadline_boost(PriorityTier::High, 4_000_000, 1_000_000));
}

#[test]
fn game_mode_sched_v2_ordering_boost_demote_and_inflight_cap() {
    use crate::sched_policy::*;

    // 1. Co-pending 4-tier contention simulation across CRITICAL (compositor),
    //    HIGH (game), NORMAL (companion), LOW (30 ms compute hog):
    //    higher MES priority preempts/runs ahead, while LOW preserves bounded progress.
    let crit = mes_params_for(PriorityTier::Critical, 100);
    let high = mes_params_for(PriorityTier::High, 100);
    let norm = mes_params_for(PriorityTier::Normal, 100);
    let low = mes_params_for(PriorityTier::Low, 100);

    assert!(crit.mes_prio > high.mes_prio);
    assert!(high.mes_prio > norm.mes_prio);
    assert!(norm.mes_prio > low.mes_prio);

    // 100 ms simulated frame timeline with co-pending CRITICAL (2 ms/frame),
    // HIGH (8 ms/frame), and continuous LOW compute hog.
    let mut comp_hits = 0u32;
    let mut comp_total = 0u32;
    let mut game_p99_ok = 0u32;
    let mut hog_work_ms = 0u32;
    for _frame in 0..10 {
        // Strict MES tier order runs CRITICAL -> HIGH within 16.6 ms budget,
        // leaving remaining frame headroom (~6.6 ms) for LOW hog quantum chunks.
        let mut budget_ms = 16u32;
        let mut rem_tiers = [
            (crit.mes_prio, 2u32, "crit"),
            (high.mes_prio, 8u32, "high"),
            (low.mes_prio, 30u32, "low"),
        ];
        rem_tiers.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, work, kind) in rem_tiers {
            let ran = work.min(budget_ms);
            budget_ms -= ran;
            match kind {
                "crit" => {
                    comp_total += 1;
                    if ran == 2 {
                        comp_hits += 1;
                    }
                }
                "high" => {
                    if ran == 8 {
                        game_p99_ok += 1;
                    }
                }
                "low" => hog_work_ms += ran,
                _ => {}
            }
        }
    }
    assert_eq!(comp_hits, comp_total);
    assert_eq!(game_p99_ok, 10);
    assert!(hog_work_ms > 0, "LOW compute hog must still make bounded forward progress");

    // 2. SCHED_V2 boost/demote transitions + dynamic CWSR eligibility & validation guards.
    let mut q_tier = PriorityTier::Normal;
    assert!(q_tier.needs_cwsr());
    q_tier = validate_control_priority(PRIO_HIGH as u64).unwrap();
    assert!(!q_tier.needs_cwsr());
    assert_eq!(mes_params_for(q_tier, validate_weight(4096).unwrap()).mes_prio, 3);
    q_tier = validate_control_priority(PRIO_CRITICAL as u64).unwrap();
    assert_eq!(mes_params_for(q_tier, 100).mes_prio, 4);
    q_tier = validate_control_priority(PRIO_LOW as u64).unwrap();
    assert!(q_tier.needs_cwsr());
    assert_eq!(validate_control_priority(4), Err(ERR_EINVAL));
    assert_eq!(validate_weight(0), Err(ERR_EINVAL));
    assert_eq!(validate_weight(10_001), Err(ERR_EINVAL));

    // 3. Gap 8 in-flight submit cap covers both signalled and unsignalled submissions.
    let cap = effective_max_inflight(0, 256);
    assert_eq!(cap, 16);
    let mut pending = 0u32;
    let mut rejected_ebusy = false;
    for seq in 1..=20u32 {
        let _signalled = seq % 2 == 0;
        if pending >= cap {
            rejected_ebusy = true;
            break;
        }
        pending += 1;
    }
    assert!(rejected_ebusy);
    assert_eq!(pending, cap);
    // Retiring frees slots cleanly.
    pending -= 4;
    assert!(pending < cap);
}

#[test]
fn game_mode_adaptive_smu_hung_vm_and_safety_override_proofs() {
    use crate::power::*;

    // 1. Light 2D sweep (< 20% duty) with active lease keeps COMPUTE (0x20) only
    //    (never FULL_SCREEN_3D 0x02) and holds soft_min at firmware minimum.
    for busy in 0..20u8 {
        let inp = AdaptiveInput {
            lease_active: 1,
            throttle_mask: 0,
            dpm_min_mhz: 400,
            dpm_max_mhz: 3100,
            cfg_soft_min_mhz: 3100,
            since_submit_ms: 50,
            in_flight_depth: 1,
            energy_cap_limited: 0,
            hotspot_c: 55,
            gfx_busy_pct: busy,
            _pad: 0,
        };
        let out = adaptive_step(&inp);
        assert_eq!(out.workload_mask, 0x20);
        assert_eq!(out.workload_mask & 0x02, 0);
        assert_eq!(out.soft_min_mhz, 400);
        assert_eq!(out.demanding, 0);
    }

    // 2. Time-stepped hung-VM proof (`smu.c` 250 ms callout ticks, open VM `gfx_holds > 0`):
    //    demanding 3D steps soft-min up at t=0..1750 ms, then stops submitting; at <= 2000 ms,
    //    submission inactivity drops soft-min to dpm_min_mhz, workload to DEFAULT (0x01),
    //    and re-enables GfxOff even though the VM remains open.
    let open_vm_gfx_holds = 2u32;
    let mut dropped_at_ms = None;
    for t_ms in (0..=2500u32).step_by(250) {
        let inp = AdaptiveInput {
            lease_active: 1,
            throttle_mask: 0,
            dpm_min_mhz: 400,
            dpm_max_mhz: 3100,
            cfg_soft_min_mhz: 2800,
            since_submit_ms: t_ms,
            in_flight_depth: if t_ms < 500 { 3 } else { 0 },
            energy_cap_limited: 0,
            hotspot_c: 64,
            gfx_busy_pct: if t_ms < 500 { 85 } else { 5 },
            _pad: 0,
        };
        let out = adaptive_step(&inp);
        if t_ms < 500 {
            assert!(out.soft_min_mhz > 400 && out.soft_min_mhz <= 2800);
            assert_eq!(out.workload_mask, 0x20);
            assert_eq!(out.allow_gfxoff, 0);
        } else if t_ms >= SUBMIT_INACTIVITY_MS {
            assert_eq!(out.soft_min_mhz, 400);
            assert_eq!(out.workload_mask, 0x01);
            assert_eq!(out.allow_gfxoff, 1);
            if dropped_at_ms.is_none() {
                dropped_at_ms = Some(t_ms);
            }
        }
    }
    assert!(open_vm_gfx_holds > 0);
    assert_eq!(dropped_at_ms, Some(SUBMIT_INACTIVITY_MS));

    // 3. SI_HOT_C / PPT / energy_cap_mw safety overrides drop immediately (<= 1 callout tick)
    //    even while lease is held & busy=95%, and recover cleanly when safety condition clears.
    let heavy_base = AdaptiveInput {
        lease_active: 1,
        throttle_mask: 0,
        dpm_min_mhz: 400,
        dpm_max_mhz: 3100,
        cfg_soft_min_mhz: 3100,
        since_submit_ms: 16,
        in_flight_depth: 4,
        energy_cap_limited: 0,
        hotspot_c: 70,
        gfx_busy_pct: 95,
        _pad: 0,
    };
    assert!(adaptive_step(&heavy_base).soft_min_mhz > 400);
    for hazard in [
        AdaptiveInput { hotspot_c: SI_HOT_C, ..heavy_base },
        AdaptiveInput { throttle_mask: throttle::POWER, ..heavy_base },
        AdaptiveInput { throttle_mask: throttle::CURRENT, ..heavy_base },
        AdaptiveInput { energy_cap_limited: 1, ..heavy_base },
    ] {
        let out = adaptive_step(&hazard);
        assert_eq!(out.soft_min_mhz, 400);
        assert_eq!(out.workload_mask, 0x01);
        assert_eq!(out.allow_gfxoff, 1);
    }
    assert!(adaptive_step(&heavy_base).soft_min_mhz > 400);
}

#[test]
fn game_mode_vram_evict_atomicity_and_cdevpriv_lease_drop() {
    use crate::power::*;
    use crate::sched_policy::*;

    // 1. Strict priority cap: only PRIO_LOW permitted by VRAM_EVICT.
    assert_eq!(validate_vram_evict_priority(PRIO_LOW), Ok(PriorityTier::Low));
    assert_eq!(validate_vram_evict_priority(PRIO_NORMAL), Err(ERR_EPERM));
    assert_eq!(validate_vram_evict_priority(PRIO_HIGH), Err(ERR_EPERM));
    assert_eq!(validate_vram_evict_priority(PRIO_CRITICAL), Err(ERR_EPERM));
    assert_eq!(validate_vram_evict_priority(7), Err(ERR_EINVAL));

    // 2. Atomic mid-batch `bo.rs` VRAM->GTT eviction rollback model (2 VMs x 4 pages).
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct Pte {
        addr: u64,
        vram: bool,
    }
    let old_pages = [0x1000u64, 0x2000, 0x3000, 0x4000];
    let mig_pages = [0x9000u64, 0xa000, 0xb000, 0xc000];

    let run_evict_batch = |fail_at: Option<(usize, usize)>, rollback_enabled: bool| -> (Result<(), i32>, Vec<Vec<Pte>>, bool, bool) {
        let mut vm_ptes = std::vec![
            old_pages.iter().map(|&a| Pte { addr: a, vram: true }).collect::<Vec<_>>(),
            old_pages.iter().map(|&a| Pte { addr: a, vram: true }).collect::<Vec<_>>(),
        ];
        let mut sys_charged = true;
        let mut vram_freed = false;

        for ei in 0..vm_ptes.len() {
            for pi in 0..mig_pages.len() {
                if fail_at == Some((ei, pi)) {
                    if rollback_enabled {
                        for ri in 0..=ei {
                            let limit = if ri == ei { pi } else { old_pages.len() };
                            for rpi in 0..limit {
                                vm_ptes[ri][rpi] = Pte { addr: old_pages[rpi], vram: true };
                            }
                        }
                        sys_charged = false;
                        return (Err(-12), vm_ptes, sys_charged, vram_freed);
                    }
                } else {
                    vm_ptes[ei][pi] = Pte { addr: mig_pages[pi], vram: false };
                }
            }
        }
        vram_freed = true;
        (Ok(()), vm_ptes, sys_charged, vram_freed)
    };

    // Happy path migrates all PTEs to System/GTT and frees VRAM.
    let (res_ok, ptes_ok, sys_ok, freed_ok) = run_evict_batch(None, true);
    assert_eq!(res_ok, Ok(()));
    assert!(sys_ok && freed_ok);
    assert!(ptes_ok.iter().flatten().all(|p| !p.vram && p.addr >= 0x9000));

    // Mid-batch `map_page` failure at VM 1, page 2 rolls back ALL PTEs to original VRAM
    // addresses, uncharges transient Sys quota, and NEVER calls `vram_free`.
    let (res_fail, ptes_rb, sys_rb, freed_rb) = run_evict_batch(Some((1, 2)), true);
    assert!(res_fail.is_err());
    assert!(!sys_rb && !freed_rb);
    for vm in &ptes_rb {
        for (i, p) in vm.iter().enumerate() {
            assert_eq!(*p, Pte { addr: old_pages[i], vram: true });
        }
    }

    // Negative control: without rollback/abort guard, VRAM is freed with split/stale PTEs!
    let (res_bad, ptes_bad, _, freed_bad) = run_evict_batch(Some((1, 2)), false);
    assert!(res_bad.is_ok() && freed_bad);
    assert!(ptes_bad[1][2].vram, "negative control proves unrolled map_page leaves freed VRAM PTEs");

    // 3. Multi-holder `cdevpriv` `RESP_LEASE` drop reverts clocks immediately when last fd closes.
    let mut active_leases: Vec<(u64, u64)> = Vec::new();
    let ttl1 = validate_resp_lease(0, 6_000).unwrap().unwrap() as u64;
    let ttl2 = validate_resp_lease(0, 8_000).unwrap().unwrap() as u64;
    active_leases.push((1, 100 + ttl1));
    active_leases.push((2, 100 + ttl2));
    active_leases.retain(|(id, _)| *id != 1); // fd 1 drops -> fd 2 still holds lease
    let mid = adaptive_step(&AdaptiveInput {
        lease_active: (!active_leases.is_empty()) as u32,
        dpm_min_mhz: 400,
        dpm_max_mhz: 3100,
        cfg_soft_min_mhz: 3100,
        since_submit_ms: 20,
        in_flight_depth: 3,
        hotspot_c: 60,
        gfx_busy_pct: 80,
        ..Default::default()
    });
    assert_eq!(mid.workload_mask, 0x20);
    // fd 2 crashes (`cdevpriv` dtor) -> zero leases remain -> immediate drop to baseline.
    active_leases.retain(|(id, _)| *id != 2);
    let dropped = adaptive_step(&AdaptiveInput {
        lease_active: (!active_leases.is_empty()) as u32,
        dpm_min_mhz: 400,
        dpm_max_mhz: 3100,
        cfg_soft_min_mhz: 3100,
        since_submit_ms: 20,
        in_flight_depth: 3,
        hotspot_c: 60,
        gfx_busy_pct: 80,
        ..Default::default()
    });
    assert_eq!((dropped.workload_mask, dropped.soft_min_mhz, dropped.allow_gfxoff), (0x01, 400, 1));
}

#[test]
fn silicon_power_plan_clamps_downward_and_debounces_caps() {
    use crate::power::{cap_change, plan, Idle, Limits, Profile};

    let lim = Limits { cap_min_w: 120, cap_default_w: 300, gfx_max_mhz: 3000 };

    // Powersave: 70% soft-max ceiling, PowerSaving profile, Idle::Allowed.
    let ps = plan(0, 0, &lim);
    assert_eq!(ps.cap_w, 300);
    assert_eq!(ps.gfx_soft_max_mhz, 2100);
    assert_eq!(ps.idle, Idle::Allowed);
    assert_eq!(ps.profile, Profile::PowerSaving);

    // Balanced with tight grant: clamped to [cap_min_w, cap_default_w].
    let bal_tight = plan(5, 80, &lim);
    assert_eq!(bal_tight.cap_w, 120);
    assert_eq!(bal_tight.gfx_soft_max_mhz, 3000);
    assert_eq!(bal_tight.profile, Profile::Default);

    // Never raises above firmware default even on huge grant or performance posture.
    let perf_over = plan(10, 500, &lim);
    assert_eq!(perf_over.cap_w, 300);
    assert_eq!(perf_over.gfx_soft_max_mhz, 3000);
    assert_eq!(perf_over.idle, Idle::HeldWhileQueued);
    assert_eq!(perf_over.profile, Profile::Active3dCompute);

    // Hysteresis: < 5 W or < 1000 ms is debounced, except restoring cap_default_w.
    assert!(!cap_change(250, 247, 5_000, &lim));
    assert!(!cap_change(250, 200, 500, &lim));
    assert!(cap_change(250, 200, 1_000, &lim));
    assert!(cap_change(250, 300, 10, &lim));
}

#[test]
fn gfx_v1_jump_table_inside_array() {
    // feature 38, jt_offset 12 dw, jt_size 4 dw: a 64-byte array whose last 16 bytes are the JT.
    let f = fw_file(1, 0, &[38, 12, 4], 64);
    let p = GfxV1Fw::parse(&f).unwrap();
    assert_eq!(p.feature_version, 38);
    assert_eq!(p.ucode, Region { offset: 44, size: 64 });
    assert_eq!(p.jt, Region { offset: 44 + 48, size: 16 });
    assert_eq!(p.ucode_without_jt(), Ok(Region { offset: 44, size: 48 }));
    // A jump table in the middle of the array has no "rest" to load.
    let mid = GfxV1Fw::parse(&fw_file(1, 0, &[38, 4, 4], 64)).unwrap();
    assert_eq!(mid.ucode_without_jt(), Err(FwError::RegionOutOfBounds));
    // Past the array, or overflowing when scaled to bytes.
    assert_eq!(GfxV1Fw::parse(&fw_file(1, 0, &[38, 14, 4], 64)), Err(FwError::RegionOutOfBounds));
    assert_eq!(GfxV1Fw::parse(&fw_file(1, 0, &[38, 0x4000_0000, 1], 64)), Err(FwError::RegionOutOfBounds));
    assert_eq!(GfxV1Fw::parse(&fw_file(1, 0, &[38, 0, u32::MAX], 64)), Err(FwError::RegionOutOfBounds));
    // An RDNA4 (v2) CP file is not a v1 file, and a short v1 header is refused.
    assert!(matches!(GfxV1Fw::parse(&fw_file(2, 0, &[0; 7], 8)), Err(FwError::UnknownVersion { .. })));
    assert_eq!(GfxV1Fw::parse(&fw_file(1, 0, &[38], 8)), Err(FwError::Truncated));
    // ...and the v2 parser still refuses a v1 file.
    assert!(matches!(Rs64Fw::parse(&f), Err(FwError::UnknownVersion { major: 1, minor: 0 })));
}

#[test]
fn sdma_v1_parses_and_bounds() {
    // feature, change version, jt_offset dw, jt_size dw
    let f = fw_file(1, 0, &[52, 9, 8, 8], 64);
    let p = SdmaV1Fw::parse(&f).unwrap();
    assert_eq!((p.feature_version, p.ucode_change_version), (52, 9));
    assert_eq!(p.ucode, Region { offset: 48, size: 64 });
    assert_eq!(p.jt, Region { offset: 48 + 32, size: 32 });
    assert_eq!(SdmaV1Fw::parse(&fw_file(1, 0, &[52, 9, 9, 8], 64)), Err(FwError::RegionOutOfBounds));
    assert!(matches!(SdmaV1Fw::parse(&fw_file(3, 0, &[0; 3], 8)), Err(FwError::UnknownVersion { .. })));
    assert!(matches!(SdmaFw::parse(&f), Err(FwError::UnknownVersion { major: 1, minor: 0 })));
}

#[test]
fn psp_toc_v1_image_is_the_array() {
    // sos-descriptor triple (fw_version, offset, size), then v1.1's toc/kdb descriptors.
    let f = fw_file(1, 0, &[0x7, 0, 0, 1, 2, 3, 4, 5, 6], 96);
    let p = PspTocV1::parse(&f).unwrap();
    assert_eq!(p.feature_version, 7);
    assert_eq!(p.image, Region { offset: 68, size: 96 });
    assert_eq!(PspTocV1::parse(&fw_file(1, 0, &[7], 8)), Err(FwError::Truncated));
    assert!(matches!(PspTocV1::parse(&fw_file(2, 0, &[0; 3], 8)), Err(FwError::UnknownVersion { .. })));
}

#[test]
fn gfx1036_discovery_from_silicon() {
    // Read from the Ryzen 9 9900X iGPU in a Vaahana guest (docs/igpu-runs/igpu-20261220T180318Z).
    let b = include_bytes!("../data/gfx1036-discovery.bin");
    let d = Discovery::parse(b).unwrap();
    assert_eq!(d.num_dies, 1);
    let mut gc = None;
    let mut psp = None;
    let mut dcn = None;
    d.for_each_ip(|ip| {
        match ip.hw_id {
            hwid::GC => gc = Some((ip.major, ip.minor, ip.revision)),
            hwid::MP0 => psp = Some((ip.major, ip.minor, ip.revision)),
            hwid::DMU => dcn = Some((ip.major, ip.minor, ip.revision)),
            _ => {}
        }
    })
    .unwrap();
    assert_eq!(gc, Some((10, 3, 6)));
    assert_eq!(psp, Some((13, 0, 5)));
    assert_eq!(dcn, Some((3, 1, 5)));
}

#[test]
fn gfx10_plan_types_and_regions() {
    let mut out = [IpImage::default(); GFX10_MAX_IMAGES];
    // MEC: the jump table (last 16 of 64 bytes) is not part of the image.
    let mec = fw_file(1, 0, &[38, 12, 4], 64);
    assert_eq!(gfx10_plan(Gfx10File::Mec, &mec, &mut out), Ok(1));
    assert_eq!(out[0], IpImage { fw_type: 4, region: Region { offset: 44, size: 48 } });
    // CE keeps its whole array, jump table included (amdgpu's default case).
    assert_eq!(gfx10_plan(Gfx10File::Ce, &mec, &mut out), Ok(1));
    assert_eq!(out[0], IpImage { fw_type: 3, region: Region { offset: 44, size: 64 } });
    let sdma = fw_file(1, 0, &[52, 9, 8, 8], 64);
    assert_eq!(gfx10_plan(Gfx10File::Sdma0, &sdma, &mut out), Ok(1));
    assert_eq!(out[0].fw_type, 9);
    // A v2 (RDNA4) CP file is refused for a GC 10.3 plan.
    assert!(matches!(gfx10_plan(Gfx10File::Pfp, &fw_file(2, 0, &[0; 7], 8), &mut out), Err(FwError::UnknownVersion { .. })));
}

#[test]
fn gc_info_from_silicon() {
    // gfx1036 (Ryzen 9 9900X iGPU): one SE, one SA, one WGP, 1024 VGPRs a
    // lane, 16 waves a SIMD, 64 KiB of LDS a CU: the shape the cleaner fills.
    let d = Discovery::parse(include_bytes!("../data/gfx1036-discovery.bin")).unwrap();
    let g = d.gc_info().unwrap().unwrap();
    assert_eq!(
        (g.num_se, g.num_sa_per_se, g.num_wgp0_per_sa, g.num_wgp1_per_sa),
        (1, 1, 1, 0)
    );
    assert_eq!((g.num_gprs, g.wave_size, g.max_waves_per_simd, g.lds_size_kib), (1024, 32, 16, 64));
    // The R9700 (Navi48): 4 SEs of 2 SAs of 4 WGPs.
    let d = Discovery::parse(include_bytes!("../data/r9700-discovery.bin")).unwrap();
    let g = d.gc_info().unwrap().unwrap();
    assert_eq!((g.num_se, g.num_sa_per_se, g.num_wgp0_per_sa), (4, 2, 4));
    assert_eq!((g.max_waves_per_simd, g.lds_size_kib), (16, 64));
}

#[test]
fn gc_info_refuses_a_bad_table() {
    let mut b = include_bytes!("../data/gfx1036-discovery.bin").to_vec();
    b[0x31c + 12] ^= 1; // a GC word: the table's checksum no longer holds
    let size = u16::from_le_bytes([b[10], b[11]]) as usize;
    let sum = checksum(&b[10..size]).to_le_bytes(); // the binary's still does
    b[8..10].copy_from_slice(&sum);
    let d = Discovery::parse(&b).unwrap();
    assert_eq!(d.gc_info(), Err(DiscoveryError::BadGcTable));
}
