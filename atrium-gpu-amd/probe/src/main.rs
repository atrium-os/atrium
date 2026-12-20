//! atrium-gpu-probe — the first, read-only look at an AMD GPU on silicon.
//!
//! Stage 2 of the R9700 bring-up (docs/spec/r9700-bare-metal.md). Before
//! atrium-gpu-amd touches real hardware we want ground truth: which IP
//! blocks the chip has, at which register bases and versions, and what the
//! firmware files we will load say about themselves. The same tool runs on
//! Ubuntu (amdgpu bound, for comparison) and on Atrium (no driver bound).
//!
//!   atrium-gpu-probe fw <dir>               parse every firmware header in <dir>
//!   atrium-gpu-probe discovery <file>       parse a saved discovery binary
//!   atrium-gpu-probe pci <bdf> [--vram-top] identity, BARs, MMIO reads
//!   atrium-gpu-probe pci <bdf> --status [--discovery <file>]
//!                                           PSP/SMU mailbox status (reads only)
//!
//! `pci` maps BAR5 (registers) read-only, except with --vram-top, which
//! writes the MM_INDEX/MM_INDEX_HI window registers to read the discovery
//! table from the top of VRAM. Never use --vram-top while amdgpu (or
//! atrium-gpu-amd) owns the device: the window is shared with the driver.
//!
//! The parsers are the kmod's own (../rs/fw.rs, ../rs/discovery.rs).

#![deny(clippy::undocumented_unsafe_blocks)]

#[allow(dead_code)]
#[path = "../../rs/fw.rs"]
mod fw;
#[allow(dead_code)]
#[path = "../../rs/discovery.rs"]
mod discovery;
#[allow(dead_code)]
#[path = "../../rs/psp_plan.rs"]
mod psp_plan;
mod mmio;

use std::path::Path;
use std::process::exit;

fn usage() -> ! {
    eprintln!("usage: atrium-gpu-probe fw <dir> | psp-plan <psp_*_sos.bin> | discovery <file> | pci <bdf|sysfs-dir> [--vram-top] [--save <file>] [--status [--discovery <file>]]");
    exit(2)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.first().map(String::as_str) {
        Some("fw") if a.len() == 2 => fw_dir(Path::new(&a[1])),
        Some("psp-plan") if a.len() == 2 => {
            let b = std::fs::read(&a[1]).unwrap_or_else(|e| die(&format!("{}: {e}", a[1])));
            let mut st = [psp_plan::Step::default(); psp_plan::MAX_STEPS];
            let n = psp_plan::plan(&b, &mut st).unwrap_or_else(|e| die(&format!("psp plan: {e:?}")));
            for (i, s) in st[..n].iter().enumerate() {
                println!("[{i}] type {:>2} version {:#010x} offset {:#08x} size {:>7} cmd {:#x}",
                    s.fw_type, s.fw_version, s.offset, s.size, s.cmd);
            }
        }
        Some("discovery") if a.len() == 2 => {
            let b = std::fs::read(&a[1]).unwrap_or_else(|e| die(&format!("{}: {e}", a[1])));
            print_discovery(&b);
        }
        Some("pci") if a.len() >= 2 => {
            let vram_top = a.iter().any(|x| x == "--vram-top");
            let arg = |k: &str| a.iter().position(|x| x == k).and_then(|i| a.get(i + 1)).cloned();
            let status = a.iter().any(|x| x == "--status");
            pci(&a[1], vram_top, arg("--save").as_deref(), status, arg("--discovery").as_deref());
        }
        _ => usage(),
    }
}

fn die(m: &str) -> ! {
    eprintln!("atrium-gpu-probe: {m}");
    exit(1)
}

fn kind_of(name: &str) -> &'static str {
    let n = name.trim_end_matches(".bin").trim_end_matches("_kicker");
    if n.starts_with("psp_") && (n.ends_with("_sos") || n.ends_with("_ta") || n.ends_with("_toc")) {
        "psp"
    } else if n.ends_with("_pfp") || n.ends_with("_me") || n.ends_with("_mec") {
        "rs64"
    } else if n.contains("_mes") {
        "mes"
    } else if n.ends_with("_imu") {
        "imu"
    } else if n.starts_with("sdma_") {
        "sdma"
    } else {
        "common"
    }
}

fn fw_dir(dir: &Path) {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".bin"))
        .collect();
    names.sort();
    let mut bad = 0;
    for n in names {
        let f = match std::fs::read(dir.join(&n)) {
            Ok(f) => f,
            Err(e) => { println!("{n}: read error {e}"); bad += 1; continue; }
        };
        let c = match fw::CommonHeader::parse(&f) {
            Ok(c) => c,
            Err(e) => { println!("{n}: REFUSED {e:?}"); bad += 1; continue; }
        };
        print!(
            "{n}: {} bytes, header v{}.{} ({} bytes), ip {}.{}, ucode ver 0x{:x}",
            f.len(), c.header_version_major, c.header_version_minor, c.header_size_bytes,
            c.ip_version_major, c.ip_version_minor, c.ucode_version
        );
        let kind = match (kind_of(&n), c.header_version_major) {
            ("rs64", 1) => "gfx-v1",
            ("sdma", 1) => "sdma-v1",
            ("psp", 1) if n.contains("_toc") => "psp-toc-v1",
            ("common", 1) if n.ends_with("_ce.bin") || n.contains("_mec2") => "gfx-v1",
            (k, _) => k,
        };
        let detail = match kind {
            "psp" => fw::PspFw::parse(&f).map(|p| {
                let mut s = format!(" psp bins={}", p.count);
                if let Some(a) = p.aux_index { s += &format!(" aux={a}"); }
                for b in p.bins() {
                    s += &format!(" [type {} ver 0x{:x} @{:#x}+{:#x}]", b.fw_type, b.fw_version, b.region.offset, b.region.size);
                }
                s
            }),
            "rs64" => fw::Rs64Fw::parse(&f).map(|p| format!(
                " rs64 feat {} ucode @{:#x}+{:#x} data @{:#x}+{:#x} start {:#x}",
                p.feature_version, p.ucode.offset, p.ucode.size, p.data.offset, p.data.size, p.ucode_start_addr)),
            "mes" => fw::MesFw::parse(&f).map(|p| format!(
                " mes ucode @{:#x}+{:#x} data @{:#x}+{:#x} start {:#x}/{:#x}",
                p.ucode.offset, p.ucode.size, p.data.offset, p.data.size, p.ucode_start_addr, p.data_start_addr)),
            "imu" => fw::ImuFw::parse(&f).map(|p| format!(
                " imu iram @{:#x}+{:#x} dram @{:#x}+{:#x}", p.iram.offset, p.iram.size, p.dram.offset, p.dram.size)),
            "sdma" => fw::SdmaFw::parse(&f).map(|p| format!(
                " sdma feat {} ucode @{:#x}+{:#x}", p.feature_version, p.ucode.offset, p.ucode.size)),
            "gfx-v1" => fw::GfxV1Fw::parse(&f).map(|p| format!(
                " cp v1 feat {} ucode @{:#x}+{:#x} jt @{:#x}+{:#x}",
                p.feature_version, p.ucode.offset, p.ucode.size, p.jt.offset, p.jt.size)),
            "sdma-v1" => fw::SdmaV1Fw::parse(&f).map(|p| format!(
                " sdma v1 feat {} ucode @{:#x}+{:#x} jt @{:#x}+{:#x}",
                p.feature_version, p.ucode.offset, p.ucode.size, p.jt.offset, p.jt.size)),
            "psp-toc-v1" => fw::PspTocV1::parse(&f).map(|p| format!(
                " psp toc v1 feat {:#x} image @{:#x}+{:#x}", p.feature_version, p.image.offset, p.image.size)),
            _ => c.ucode(&f).map(|r| format!(" ucode @{:#x}+{:#x}", r.offset, r.size)),
        };
        match detail {
            Ok(d) => println!("{d}"),
            Err(e) => { println!(" DETAIL REFUSED {e:?}"); bad += 1; }
        }
    }
    if bad > 0 { exit(1); }
}

fn hw_name(id: u16) -> &'static str {
    use discovery::hwid::*;
    match id {
        MP1 => "MP1(SMU)", THM => "THM", SMUIO => "SMUIO", FUSE => "FUSE", CLKA => "CLKA",
        PWR => "PWR", GC => "GC", VCN => "VCN", MMHUB => "MMHUB", ATHUB => "ATHUB",
        DBGU_NBIO => "DBGU_NBIO", DFX => "DFX", OSSSYS => "OSSSYS(IH)", HDP => "HDP",
        SDMA0 => "SDMA0", SDMA1 => "SDMA1", ISP => "ISP", DF => "DF", DFX_DAT => "DFX_DAT",
        PCIE => "PCIE", LSDMA => "LSDMA", NBIF => "NBIF", SYSTEMHUB => "SYSTEMHUB", UMC => "UMC",
        MP0 => "MP0(PSP)", DMU => "DMU(DCN)", DIO => "DIO", DAZ => "DAZ",
        _ => "?",
    }
}

fn print_discovery(b: &[u8]) {
    let d = discovery::Discovery::parse(b).unwrap_or_else(|e| die(&format!("discovery: {e:?}")));
    println!("discovery binary v{}.{}, ip table v{}, {} die(s)", d.version_major, d.version_minor, d.ip_version, d.num_dies);
    for (i, t) in d.tables.iter().enumerate() {
        if t.size != 0 { println!("  table {i}: offset {:#x} size {:#x}", t.offset, t.size); }
    }
    d.for_each_ip(|ip| {
        let bases: Vec<String> = ip.bases().iter().map(|b| format!("{b:#x}")).collect();
        println!(
            "  die {} hw {:>3} {:<11} inst {} v{}.{}.{} var {:#04x} bases [{}]",
            ip.die, ip.hw_id, hw_name(ip.hw_id), ip.instance, ip.major, ip.minor, ip.revision,
            ip.variant_byte, bases.join(", ")
        );
    })
    .unwrap_or_else(|e| die(&format!("discovery walk: {e:?}")));
}

fn pci(dev: &str, vram_top: bool, save: Option<&str>, status: bool, disc_file: Option<&str>) {
    let mut m = mmio::Device::open(dev).unwrap_or_else(|e| die(&e));
    println!("{}", m.describe());
    // Fixed-offset registers that need no discovery (NBIO/BIF early window).
    let memsize = m.read32(mmio::RCC_CONFIG_MEMSIZE);
    println!("RCC_CONFIG_MEMSIZE = {memsize:#x} ({} MiB VRAM)", memsize);
    if let Some(f) = disc_file {
        let bin = std::fs::read(f).unwrap_or_else(|e| die(&format!("{f}: {e}")));
        if status { print_status(&mut m, &bin); } else { print_discovery(&bin); }
        return;
    }
    if !vram_top {
        println!("(pass --vram-top, with no driver bound, to read the discovery table)");
        return;
    }
    if memsize == 0 || memsize == 0xffff_ffff {
        die("VRAM size unreadable; not touching the MM window");
    }
    let top = (memsize as u64) << 20;
    let base = top - discovery::DISCOVERY_TMR_OFFSET_FROM_TOP;
    let bin = m.read_vram(base, discovery::DISCOVERY_TMR_SIZE).unwrap_or_else(|e| die(&e));
    if let Some(p) = save {
        std::fs::write(p, &bin).unwrap_or_else(|e| die(&format!("{p}: {e}")));
        println!("saved {} bytes to {p}", bin.len());
    }
    if status { print_status(&mut m, &bin); } else { print_discovery(&bin); }
}

/// Mailbox registers by IP version: (block, offset within base segment,
/// base index, name). Offsets from the MIT-licensed mp_*_offset.h; only
/// versions checked against those headers are listed, anything else is
/// reported as unsupported rather than guessed.
fn status_regs(hw: u16, major: u8, minor: u8, rev: u8) -> Option<&'static [(usize, usize, &'static str)]> {
    use discovery::hwid::*;
    match (hw, major, minor, rev) {
        // MP1 (SMU) 13.0.5, the RDNA2 APU (smu_v13_0_5_ppt.c): message in
        // C2PMSG_2, argument in C2PMSG_34, response in C2PMSG_33. These sit
        // past BAR5 and are read through the NBIO indirect pair.
        (MP1, 13, 0, 5) => Some(&[
            (0xbee142 + 0xb00000 / 4, 0, "C2PMSG_2 (msg)"),
            (0xbee262 + 0xb00000 / 4, 0, "C2PMSG_34 (arg)"),
            (0xbee261 + 0xb00000 / 4, 0, "C2PMSG_33 (resp)"),
        ]),
        // MMHUB 2.3/2.4 (mmhub_2_3_0_offset.h, segment 1): the VRAM carve-out
        // in the GPU's address space, as the platform left it.
        (MMHUB, 2, 3, _) | (MMHUB, 2, 4, _) => Some(&[
            (0x8ec, 1, "MMMC_VM_FB_LOCATION_BASE"),
            (0x8ed, 1, "MMMC_VM_FB_LOCATION_TOP"),
            (0x8d7, 1, "MMMC_VM_FB_OFFSET"),
            (0x8ee, 1, "MMMC_VM_AGP_TOP"),
            (0x8ef, 1, "MMMC_VM_AGP_BOT"),
            (0x8f0, 1, "MMMC_VM_AGP_BASE"),
            (0x8f1, 1, "MMMC_VM_SYSTEM_APERTURE_LOW"),
            (0x8f2, 1, "MMMC_VM_SYSTEM_APERTURE_HIGH"),
        ]),
        // GC 10.3 (gc_10_3_0_offset.h): powered? how far did the RLC get?
        (GC, 10, 3, _) => Some(&[
            (0x13de, 0, "GB_ADDR_CONFIG"),
            (0x0da4, 0, "GRBM_STATUS"),
            (0x0da2, 0, "GRBM_STATUS2"),
            (0x0f40, 0, "CP_STAT"),
            (0x0f56, 0, "CP_ME_CNTL"),
            (0x0f55, 0, "CP_MEC_CNTL"),
            (0x4c00, 1, "RLC_CNTL"),
            (0x4c04, 1, "RLC_STAT"),
            (0x4c43, 1, "RLC_PG_CNTL"),
            (0x4e6e, 1, "RLC_GPM_STAT"),
            (0x4e8d, 1, "RLC_RLCS_BOOTLOAD_STATUS"),
        ]),
        // MP0 (PSP) 13.x/14.x: C2PMSG_35 bootloader mailbox (bit 31 = ready),
        // C2PMSG_64 ring/GPCOM mailbox (bit 31 = response), C2PMSG_81 sOS
        // sign of life (non-zero = sOS running), 58-63/79-80 scratch.
        (MP0, 13, _, _) | (MP0, 14, _, _) => Some(&[
            (0x63, 0, "C2PMSG_35 (bootloader mbox)"),
            (0x80, 0, "C2PMSG_64 (ring mbox)"),
            (0x91, 0, "C2PMSG_81 (sOS sign of life)"),
            (0x7c, 0, "C2PMSG_60"), (0x7d, 0, "C2PMSG_61"),
            (0x7e, 0, "C2PMSG_62"), (0x7f, 0, "C2PMSG_63"),
        ]),
        // MP1 (SMU) 13.x/14.x: message / argument / response mailboxes.
        (MP1, 13, _, _) | (MP1, 14, _, _) => Some(&[
            (0x82, 1, "C2PMSG_66 (msg)"),
            (0x92, 1, "C2PMSG_82 (arg)"),
            (0x9a, 1, "C2PMSG_90 (resp)"),
        ]),
        // MMHUB 4.x (mmhub_4_1_0_offset.h, segment 0): where VRAM sits in
        // the GPU's address space, as the VBIOS left it. FB_LOCATION_* are in
        // 16 MiB units (<< 24); stage 3 puts the PSP buffers in VRAM at
        // MC = (FB_LOCATION_BASE << 24) + offset.
        (MMHUB, 4, _, _) => Some(&[
            (0x554, 0, "MMMC_VM_FB_LOCATION_BASE"),
            (0x555, 0, "MMMC_VM_FB_LOCATION_TOP"),
            (0x4c7, 0, "MMMC_VM_FB_OFFSET"),
            (0x556, 0, "MMMC_VM_AGP_TOP"),
            (0x557, 0, "MMMC_VM_AGP_BOT"),
            (0x558, 0, "MMMC_VM_AGP_BASE"),
            (0x559, 0, "MMMC_VM_SYSTEM_APERTURE_LOW"),
            (0x55a, 0, "MMMC_VM_SYSTEM_APERTURE_HIGH"),
        ]),
        // GC 12.x (gc_12_0_0_offset.h): is graphics powered, and how far did
        // the RLC/IMU boot get? GB_ADDR_CONFIG is never 0 on a powered GC.
        (GC, 12, _, _) => Some(&[
            (0x13de, 0, "GB_ADDR_CONFIG"),
            (0x0da4, 0, "GRBM_STATUS"),
            (0x0da2, 0, "GRBM_STATUS2"),
            (0x0f40, 0, "CP_STAT"),
            (0x4c00, 1, "RLC_CNTL"),
            (0x4c04, 1, "RLC_STAT"),
            (0x4c43, 1, "RLC_PG_CNTL"),
            (0x4e6c, 1, "RLC_GPM_STAT"),
            (0x4e7c, 1, "RLC_RLCS_BOOTLOAD_STATUS"),
            (0x40b6, 1, "GFX_IMU_CORE_CTRL"),
            (0x40bc, 1, "GFX_IMU_GFX_RESET_CTRL"),
            (0x0803, 1, "CP_ME_CNTL"),
            (0x2904, 1, "CP_MEC_RS64_CNTL"),
            (0x2807, 1, "CP_MES_CNTL"),
        ]),
        _ => None,
    }
}

/// NBIO's indirect register pair for this part, as byte offsets in BAR5:
/// PCIE_INDEX2 / PCIE_DATA2 (nbio_7_2_0_offset.h, used for NBIF 7.2-7.5).
fn indirect_pair(d: &discovery::Discovery) -> Option<(usize, usize)> {
    let ip = d.find(discovery::hwid::NBIF, 0).ok()??;
    match (ip.major, ip.minor) {
        (7, 2..=5) => {
            let base = *ip.bases().first()? as usize;
            Some(((base + 0xe) * 4, (base + 0xf) * 4))
        }
        _ => None,
    }
}

fn print_status(m: &mut mmio::Device, bin: &[u8]) {
    let d = discovery::Discovery::parse(bin).unwrap_or_else(|e| die(&format!("discovery: {e:?}")));
    let mut pair = indirect_pair(&d);
    // Positive control: a register BAR5 also reaches directly must read the
    // same through the indirect pair, or the pair is not trusted.
    if let Some((i, dt)) = pair {
        let direct = m.read32(mmio::RCC_CONFIG_MEMSIZE);
        match m.read_indirect(i, dt, mmio::RCC_CONFIG_MEMSIZE as u64) {
            Ok(v) if v == direct => println!("indirect pair @ {i:#x}/{dt:#x}: self-check ok ({v:#x})"),
            Ok(v) => { println!("indirect pair @ {i:#x}/{dt:#x}: self-check FAILED ({v:#x} != {direct:#x})"); pair = None; }
            Err(e) => { println!("indirect pair: {e}"); pair = None; }
        }
    }
    for hw in [discovery::hwid::MP0, discovery::hwid::MP1, discovery::hwid::MMHUB, discovery::hwid::GC] {
        let ip = match d.find(hw, 0) {
            Ok(Some(ip)) => ip,
            _ => { println!("{}: not in the discovery table", hw_name(hw)); continue; }
        };
        println!("{} v{}.{}.{}", hw_name(hw), ip.major, ip.minor, ip.revision);
        let Some(regs) = status_regs(hw, ip.major, ip.minor, ip.revision) else {
            println!("  unsupported version: no register map, nothing read");
            continue;
        };
        for &(off, idx, name) in regs {
            let Some(&base) = ip.bases().get(idx) else { println!("  {name}: no base {idx}"); continue };
            let byte = ((base as usize) + off) * 4;
            if byte + 4 > m.len() {
                match pair {
                    Some((i, dt)) => match m.read_indirect(i, dt, byte as u64) {
                        Ok(v) => println!("  {name:<28} @ {byte:#08x} = {v:#010x} (indirect)"),
                        Err(e) => println!("  {name}: offset {byte:#x} outside BAR5: {e}"),
                    },
                    None => println!("  {name}: offset {byte:#x} outside BAR5, no indirect pair known"),
                }
                continue;
            }
            println!("  {name:<28} @ {byte:#08x} = {:#010x}", m.read32(byte));
        }
    }
}
