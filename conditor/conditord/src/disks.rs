//! GEOM XML disk discovery, live-media parent-chain hard-blocking, and OS/partition
//! signature heuristics (`docs/spec/conditor.md` §5).
//!
//! Uses a bounded, zero-dependency pure-Rust XML parser for `kern.geom.confxml`
//! so host macOS tests can exercise exact FreeBSD GEOM topologies without external
//! XML crates.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use conditor_proto::{
    is_supported_disk_node, BlockReason, DetectedOs, DiskIdentity, DiskInfo, DiskList, FreeRegion,
    PartitionInfo, PartitionTableKind, ALIGNMENT_BYTES, MAX_DISKS, MAX_FREE_REGIONS_PER_DISK,
    MAX_PARTITIONS_PER_DISK,
};

use crate::probe::sanitize_ascii;

/// Hard bounds for parsing untrusted/kernel `kern.geom.confxml`.
pub const MAX_GEOM_XML_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_XML_DEPTH: usize = 32;
pub const MAX_XML_NODES: usize = 65_536;

/// Runtime system state combined with `kern.geom.confxml` to block active/live disks.
#[derive(Debug, Clone, Default)]
pub struct ActiveSystemState {
    /// Device or GEOM label backing `/` (e.g. `"/dev/gpt/atrium-live"`, `"da0p2"`).
    pub live_root_sources: Vec<String>,
    /// Active `(source_dev, mountpoint)` pairs (from `getfsstat`).
    pub active_mounts: Vec<(String, String)>,
    /// Active swap devices (e.g. `"/dev/ada0p3"`).
    pub active_swaps: Vec<String>,
    /// Imported ZFS pool vdevs `(vdev_name, pool_name)`.
    pub imported_zpools: Vec<(String, String)>,
}

/// Optional read-only header/ESP inspection callback supplied by the platform or test.
pub trait PartitionInspector {
    /// Read up to `128 KiB` from the start of partition `dev_node` (`None` if unreadable).
    fn read_header(&self, dev_node: &str) -> Option<Vec<u8>>;
    /// Inspect an EFI System Partition for Microsoft/Atrium/FreeBSD boot loaders and free bytes.
    fn inspect_esp(&self, dev_node: &str) -> EspProbeResult {
        let _ = dev_node;
        EspProbeResult::default()
    }
}

#[derive(Debug, Clone, Default)]
pub struct EspProbeResult {
    pub has_microsoft_boot: bool,
    pub has_atrium_boot: bool,
    pub has_freebsd_boot: bool,
    pub free_bytes: Option<u64>,
}

/// No-op inspector for pure XML tests without block devices.
pub struct NoopInspector;
impl PartitionInspector for NoopInspector {
    fn read_header(&self, _dev_node: &str) -> Option<Vec<u8>> {
        None
    }
}

/// Disk probe abstraction for real FreeBSD systems and deterministic tests.
pub trait DiskProbe: Send + Sync {
    fn list_disks(&self, generation: u64) -> Result<DiskList, String>;
}

/// Deterministic mock disk probe for host tests and `--dry-run` mode.
#[derive(Debug, Clone)]
pub struct MockDiskProbe {
    pub disks: Vec<DiskInfo>,
}

impl MockDiskProbe {
    pub fn default_dual_disk() -> Self {
        let gib = 1024 * 1024 * 1024u64;
        Self {
            disks: vec![
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "da0".into(),
                        bus_path: "usb0:1".into(),
                        model: "Atrium Live USB".into(),
                        serial: "LIVE-USB-0001".into(),
                        wwn_or_eui64: None,
                        size_bytes: 8 * gib,
                        logical_sector_size: 512,
                        physical_sector_size: 512,
                        generation: 1,
                    },
                    table_kind: PartitionTableKind::Gpt,
                    partitions: vec![PartitionInfo {
                        index: 1,
                        dev_node: "da0p1".into(),
                        label: Some("atrium-live".into()),
                        part_type: "freebsd-ufs".into(),
                        offset_bytes: ALIGNMENT_BYTES,
                        size_bytes: 4 * gib,
                        detected_os: DetectedOs::AtriumTessera,
                        mounted_at: Some("/".into()),
                        active_swap: false,
                    }],
                    free_regions: vec![],
                    blocked_reason: Some(BlockReason::LiveMedia),
                    is_removable: true,
                },
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "nda0".into(),
                        bus_path: "pci0:1:0:0".into(),
                        model: "Atrium Virtual NVMe".into(),
                        serial: "NVME-MOCK-0001".into(),
                        wwn_or_eui64: Some("eui.0025388a00000001".into()),
                        size_bytes: 64 * gib,
                        logical_sector_size: 512,
                        physical_sector_size: 4096,
                        generation: 1,
                    },
                    table_kind: PartitionTableKind::Empty,
                    partitions: vec![],
                    free_regions: vec![FreeRegion {
                        offset_bytes: ALIGNMENT_BYTES,
                        size_bytes: 64 * gib - 2 * ALIGNMENT_BYTES,
                    }],
                    blocked_reason: None,
                    is_removable: false,
                },
            ],
        }
    }
}

impl DiskProbe for MockDiskProbe {
    fn list_disks(&self, generation: u64) -> Result<DiskList, String> {
        let mut disks = self.disks.clone();
        for d in &mut disks {
            d.identity.generation = generation;
        }
        Ok(DiskList { generation, disks })
    }
}

// ── Minimal Bounded Pure-Rust XML DOM Parser ────────────────────────────────

#[derive(Debug, Clone)]
struct XmlNode {
    tag: String,
    attrs: BTreeMap<String, String>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn child_text(&self, tag: &str) -> Option<&str> {
        self.children
            .iter()
            .find(|c| c.tag == tag)
            .map(|c| c.text.trim())
    }

    fn child(&self, tag: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.tag == tag)
    }

    fn children_named<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.tag == tag)
    }
}

fn unescape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn parse_xml_bounded(xml: &str) -> Result<XmlNode, String> {
    if xml.len() > MAX_GEOM_XML_BYTES {
        return Err(format!(
            "GEOM XML {} bytes exceeds limit {}",
            xml.len(),
            MAX_GEOM_XML_BYTES
        ));
    }
    let bytes = xml.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    let mut node_count = 0usize;

    while pos < bytes.len() {
        if let Some(lt_rel) = xml[pos..].find('<') {
            let text_slice = &xml[pos..pos + lt_rel];
            if !text_slice.is_empty() {
                if let Some(top) = stack.last_mut() {
                    if text_slice.bytes().any(|b| !b.is_ascii_whitespace()) {
                        top.text.push_str(&unescape_xml(text_slice));
                    }
                }
            }
            pos += lt_rel;
        } else {
            break;
        }

        // Comments: <!-- ... -->
        if xml[pos..].starts_with("<!--") {
            let end = xml[pos + 4..]
                .find("-->")
                .ok_or_else(|| "unterminated XML comment".to_string())?;
            pos = pos + 4 + end + 3;
            continue;
        }
        // Processing instructions: <?...?>
        if xml[pos..].starts_with("<?") {
            let end = xml[pos + 2..]
                .find("?>")
                .ok_or_else(|| "unterminated XML processing instruction".to_string())?;
            pos = pos + 2 + end + 2;
            continue;
        }
        // CDATA: <![CDATA[...]]>
        if xml[pos..].starts_with("<![CDATA[") {
            let end = xml[pos + 9..]
                .find("]]>")
                .ok_or_else(|| "unterminated XML CDATA".to_string())?;
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&xml[pos + 9..pos + 9 + end]);
            }
            pos = pos + 9 + end + 3;
            continue;
        }
        // DOCTYPE / declaration: <!...>
        if xml[pos..].starts_with("<!") {
            let end = xml[pos + 2..]
                .find('>')
                .ok_or_else(|| "unterminated XML declaration".to_string())?;
            pos = pos + 2 + end + 1;
            continue;
        }

        // Closing tag: </tag>
        if xml[pos..].starts_with("</") {
            let gt = xml[pos + 2..]
                .find('>')
                .ok_or_else(|| "unterminated closing XML tag".to_string())?;
            let close_name = xml[pos + 2..pos + 2 + gt].trim();
            let popped = stack
                .pop()
                .ok_or_else(|| format!("unexpected closing tag </{close_name}>"))?;
            if popped.tag != close_name {
                return Err(format!(
                    "mismatched closing tag </{close_name}> for <{}>",
                    popped.tag
                ));
            }
            if let Some(parent) = stack.last_mut() {
                parent.children.push(popped);
            } else {
                root = Some(popped);
            }
            pos = pos + 2 + gt + 1;
            continue;
        }

        // Opening or self-closing tag: <tag attr="val" ... [/]>
        let tag_start = pos + 1;
        let gt_rel = find_tag_end(&xml[tag_start..])
            .ok_or_else(|| "unterminated opening XML tag".to_string())?;
        let raw_inner = &xml[tag_start..tag_start + gt_rel];
        pos = tag_start + gt_rel + 1;

        let trimmed = raw_inner.trim();
        let (content, self_closing) = if let Some(stripped) = trimmed.strip_suffix('/') {
            (stripped.trim(), true)
        } else {
            (trimmed, false)
        };

        let (tag, attrs) = parse_tag_and_attrs(content)?;
        node_count += 1;
        if node_count > MAX_XML_NODES {
            return Err(format!("XML node count exceeds limit {MAX_XML_NODES}"));
        }
        let node = XmlNode {
            tag,
            attrs,
            text: String::new(),
            children: Vec::new(),
        };

        if self_closing {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(node);
            } else {
                root = Some(node);
            }
        } else {
            if stack.len() >= MAX_XML_DEPTH {
                return Err(format!("XML nesting depth exceeds limit {MAX_XML_DEPTH}"));
            }
            stack.push(node);
        }
    }

    if !stack.is_empty() {
        return Err(format!("unclosed XML tag <{}>", stack[0].tag));
    }
    root.ok_or_else(|| "empty GEOM XML document".to_string())
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut in_quote: Option<u8> = None;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        match in_quote {
            Some(q) if b == q => in_quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => in_quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

fn parse_tag_and_attrs(content: &str) -> Result<(String, BTreeMap<String, String>), String> {
    let mut attrs = BTreeMap::new();
    let bytes = content.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == 0 {
        return Err("empty XML tag name".to_string());
    }
    let tag = content[..i].to_string();

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = content[key_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(format!("malformed attribute '{key}' in <{tag}>"));
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(format!("unquoted attribute value for '{key}' in <{tag}>"));
        }
        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!("unterminated attribute value for '{key}'"));
        }
        let val = unescape_xml(&content[val_start..i]);
        i += 1;
        attrs.insert(key, val);
    }

    Ok((tag, attrs))
}

// ── GEOM Graph & OS/Partition Heuristics ────────────────────────────────────

#[derive(Debug, Clone)]
struct GeomProvider {
    id: String,
    name: String,
    class_name: String,
    geom_id: String,
    mediasize: u64,
    sectorsize: u32,
    stripesize: u32,
    config: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
struct GeomObject {
    class_name: String,
    scheme: Option<String>,
    provider_ids: Vec<String>,
    consumer_provider_refs: Vec<String>,
}

fn strip_dev_prefix(dev: &str) -> &str {
    dev.trim().strip_prefix("/dev/").unwrap_or(dev.trim())
}

/// Walk from any GEOM provider name (e.g. `gpt/atrium-live`, `da0p2`, `da0p2.eli`)
/// down through GEOM consumers to all backing `DISK` class provider names.
fn resolve_backing_disks(
    source_name: &str,
    providers_by_id: &HashMap<String, GeomProvider>,
    provider_ids_by_name: &HashMap<String, Vec<String>>,
    geoms_by_id: &HashMap<String, GeomObject>,
) -> BTreeSet<String> {
    let clean = strip_dev_prefix(source_name);
    let mut disks = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    if let Some(ids) = provider_ids_by_name.get(clean) {
        queue.extend(ids.iter().cloned());
    }
    // Also check base partition/disk name if source was a direct device name not indexed under LABEL.
    if queue.is_empty() {
        if let Some(base) = extract_disk_base(clean) {
            if let Some(ids) = provider_ids_by_name.get(base) {
                queue.extend(ids.iter().cloned());
            }
        }
    }

    while let Some(pid) = queue.pop() {
        if !visited.insert(pid.clone()) {
            continue;
        }
        let Some(prov) = providers_by_id.get(&pid) else {
            continue;
        };
        if prov.class_name == "DISK" {
            disks.insert(prov.name.clone());
            continue;
        }
        if let Some(geom) = geoms_by_id.get(&prov.geom_id) {
            for parent_ref in &geom.consumer_provider_refs {
                if !visited.contains(parent_ref) {
                    queue.push(parent_ref.clone());
                }
            }
        }
    }
    disks
}

fn extract_disk_base(dev: &str) -> Option<&str> {
    let clean = strip_dev_prefix(dev);
    let bytes = clean.as_bytes();
    let alpha_end = bytes.iter().take_while(|b| b.is_ascii_lowercase()).count();
    if alpha_end == 0 {
        return None;
    }
    let unit_end = alpha_end
        + bytes[alpha_end..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
    if unit_end == alpha_end {
        return None;
    }
    Some(&clean[..unit_end])
}

/// Inspect raw partition header bytes and GPT/MBR type metadata to detect OS/filesystem.
pub fn detect_os_from_header(
    part_type: &str,
    rawtype: Option<&str>,
    label: Option<&str>,
    header: Option<&[u8]>,
    esp_probe: Option<&EspProbeResult>,
) -> DetectedOs {
    let pt_lower = part_type.to_ascii_lowercase();
    let rt_lower = rawtype.unwrap_or("").to_ascii_lowercase();

    // EFI System Partition
    if pt_lower == "efi"
        || rt_lower == "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
        || rt_lower == "239"
    {
        let esp = esp_probe.cloned().unwrap_or_default();
        return DetectedOs::EfiSystemPartition {
            has_microsoft_boot: esp.has_microsoft_boot,
            has_atrium_boot: esp.has_atrium_boot,
            has_freebsd_boot: esp.has_freebsd_boot,
            free_bytes: esp.free_bytes,
        };
    }

    // Microsoft Reserved Partition (MSR)
    if pt_lower == "ms-reserved" || rt_lower == "e3c9e316-0b5c-4db8-817d-f92df00215ae" {
        return DetectedOs::WindowsMsr;
    }

    // Windows Recovery Environment (WinRE)
    if pt_lower == "ms-recovery" || rt_lower == "de94bba4-06d1-4d40-a16a-bfd50179d6ac" {
        return DetectedOs::WindowsRecovery;
    }

    // FreeBSD Swap
    if pt_lower == "freebsd-swap"
        || pt_lower == "linux-swap"
        || rt_lower == "516e7cb5-6ecf-11d6-8ff8-00022d09712b"
    {
        return DetectedOs::Swap;
    }

    // FreeBSD ZFS
    if pt_lower == "freebsd-zfs" || rt_lower == "516e7cba-6ecf-11d6-8ff8-00022d09712b" {
        return DetectedOs::FreeBsd { fs: "zfs".into() };
    }

    // Linux LVM
    if pt_lower == "linux-lvm" || rt_lower == "e6d6d379-b607-44c2-a2f2-3579d668f616" {
        return DetectedOs::Linux {
            fs: "lvm".into(),
            luks: false,
        };
    }

    // Inspect magic bytes if available
    if let Some(buf) = header {
        // BitLocker header signature at offset 3: "-FVE-FS-"
        if buf.len() >= 11 && &buf[3..11] == b"-FVE-FS-" {
            return DetectedOs::Windows {
                bitlocker: true,
                fast_startup_dirty: false,
            };
        }
        // NTFS header signature at offset 3: "NTFS    "
        if buf.len() >= 11 && &buf[3..11] == b"NTFS    " {
            // Heuristic: if a test/image sets the custom NTFS dirty marker in reserved bytes
            // or hibernation signature at sector offset, surface `fast_startup_dirty`.
            let dirty = buf.windows(8).any(|w| w == b"HIBRFAST");
            return DetectedOs::Windows {
                bitlocker: false,
                fast_startup_dirty: dirty,
            };
        }
        // LUKS header magic: "LUKS\xba\xbe" at offset 0
        if buf.len() >= 6 && &buf[0..6] == b"LUKS\xba\xbe" {
            return DetectedOs::Linux {
                fs: "luks".into(),
                luks: true,
            };
        }
        // XFS superblock magic: "XFSB" at offset 0
        if buf.len() >= 4 && &buf[0..4] == b"XFSB" {
            return DetectedOs::Linux {
                fs: "xfs".into(),
                luks: false,
            };
        }
        // ext2/ext3/ext4 superblock magic 0xEF53 (LE) at offset 1024 + 56 = 1080
        if buf.len() >= 1082 && buf[1080] == 0x53 && buf[1081] == 0xEF {
            return DetectedOs::Linux {
                fs: "ext4".into(),
                luks: false,
            };
        }
        // btrfs superblock magic "_BHRfS_M" at offset 0x10040 (65600)
        if buf.len() >= 0x10048 && &buf[0x10040..0x10048] == b"_BHRfS_M" {
            return DetectedOs::Linux {
                fs: "btrfs".into(),
                luks: false,
            };
        }
        // Atrium Tessera magic
        if buf.len() >= 8 && (&buf[0..8] == b"TESSERA\0" || &buf[0..7] == b"ATRTESS") {
            return DetectedOs::AtriumTessera;
        }
    }

    // Fallback by partition type / GPT label
    if pt_lower == "freebsd-ufs" || rt_lower == "516e7cb6-6ecf-11d6-8ff8-00022d09712b" {
        if label.is_some_and(|l| l.starts_with("atrium-")) {
            return DetectedOs::AtriumTessera;
        }
        return DetectedOs::FreeBsd { fs: "ufs".into() };
    }
    if pt_lower == "ms-basic-data" || rt_lower == "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7" {
        return DetectedOs::Windows {
            bitlocker: false,
            fast_startup_dirty: false,
        };
    }
    if pt_lower == "linux-data" || rt_lower == "0fc63daf-8483-4772-8e79-3d69d8477de4" {
        return DetectedOs::Linux {
            fs: "linux".into(),
            luks: false,
        };
    }

    DetectedOs::Unknown
}

fn compute_free_regions(disk_size: u64, partitions: &[PartitionInfo]) -> Vec<FreeRegion> {
    let start_bound = ALIGNMENT_BYTES;
    let end_bound = disk_size.saturating_sub(ALIGNMENT_BYTES);
    let end_aligned = end_bound - (end_bound % ALIGNMENT_BYTES);
    if end_aligned <= start_bound {
        return Vec::new();
    }

    let mut intervals: Vec<(u64, u64)> = partitions
        .iter()
        .map(|p| (p.offset_bytes, p.offset_bytes.saturating_add(p.size_bytes)))
        .collect();
    intervals.sort_by_key(|&(s, _)| s);

    let mut regions = Vec::new();
    let mut cursor = start_bound;
    for (s, e) in intervals {
        if s > cursor {
            if let Some((offset_bytes, size_bytes)) = aligned_free_span(cursor, s, end_aligned) {
                regions.push(FreeRegion {
                    offset_bytes,
                    size_bytes,
                });
                if regions.len() >= MAX_FREE_REGIONS_PER_DISK {
                    return regions;
                }
            }
        }
        if e > cursor {
            cursor = e;
        }
    }
    if end_aligned > cursor {
        if let Some((offset_bytes, size_bytes)) =
            aligned_free_span(cursor, end_aligned, end_aligned)
        {
            regions.push(FreeRegion {
                offset_bytes,
                size_bytes,
            });
        }
    }
    regions
}

/// Align an unallocated `[cursor, limit)` gap to `ALIGNMENT_BYTES`, clamping to `end_aligned`.
pub(crate) fn aligned_free_span(cursor: u64, limit: u64, end_aligned: u64) -> Option<(u64, u64)> {
    let gap_start = align_up_1m(cursor);
    let clamped = limit.min(end_aligned);
    let gap_end = clamped - (clamped % ALIGNMENT_BYTES);
    let size = gap_end.checked_sub(gap_start)?;
    (size >= ALIGNMENT_BYTES).then_some((gap_start, size))
}

pub(crate) fn align_up_1m(v: u64) -> u64 {
    let rem = v % ALIGNMENT_BYTES;
    if rem == 0 {
        v
    } else {
        v.saturating_add(ALIGNMENT_BYTES - rem)
    }
}

/// Parse FreeBSD `kern.geom.confxml` together with live mount/swap/zpool state
/// into a complete, hard-blocked [`DiskList`].
pub fn parse_geom_confxml(
    xml: &str,
    generation: u64,
    active: &ActiveSystemState,
    inspector: &dyn PartitionInspector,
) -> Result<DiskList, String> {
    let mesh = parse_xml_bounded(xml)?;
    if mesh.tag != "mesh" {
        return Err(format!("expected <mesh> root in GEOM XML, got <{}>", mesh.tag));
    }

    let mut providers_by_id: HashMap<String, GeomProvider> = HashMap::new();
    let mut provider_ids_by_name: HashMap<String, Vec<String>> = HashMap::new();
    let mut geoms_by_id: HashMap<String, GeomObject> = HashMap::new();

    for class_node in mesh.children_named("class") {
        let class_name = class_node.child_text("name").unwrap_or("").to_string();
        for geom_node in class_node.children_named("geom") {
            let geom_id = geom_node.attrs.get("id").cloned().unwrap_or_default();
            let scheme = geom_node
                .child("config")
                .and_then(|c| c.child_text("scheme"))
                .map(|s| s.to_string());

            let mut provider_ids = Vec::new();
            for prov_node in geom_node.children_named("provider") {
                let pid = prov_node.attrs.get("id").cloned().unwrap_or_default();
                let pname = prov_node.child_text("name").unwrap_or("").to_string();
                let mediasize = prov_node
                    .child_text("mediasize")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let sectorsize = prov_node
                    .child_text("sectorsize")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(512);
                let stripesize = prov_node
                    .child_text("stripesize")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);

                let mut config = BTreeMap::new();
                if let Some(cfg) = prov_node.child("config") {
                    for item in &cfg.children {
                        config.insert(item.tag.clone(), item.text.trim().to_string());
                    }
                }

                if !pid.is_empty() {
                    provider_ids.push(pid.clone());
                    provider_ids_by_name
                        .entry(pname.clone())
                        .or_default()
                        .push(pid.clone());
                    providers_by_id.insert(
                        pid.clone(),
                        GeomProvider {
                            id: pid,
                            name: pname,
                            class_name: class_name.clone(),
                            geom_id: geom_id.clone(),
                            mediasize,
                            sectorsize,
                            stripesize,
                            config,
                        },
                    );
                }
            }

            let mut consumer_provider_refs = Vec::new();
            for cons_node in geom_node.children_named("consumer") {
                if let Some(p) = cons_node.child("provider") {
                    if let Some(r) = p.attrs.get("ref") {
                        consumer_provider_refs.push(r.clone());
                    }
                }
            }

            if !geom_id.is_empty() {
                geoms_by_id.insert(
                    geom_id,
                    GeomObject {
                        class_name: class_name.clone(),
                        scheme,
                        provider_ids,
                        consumer_provider_refs,
                    },
                );
            }
        }
    }

    // Build reverse lookup for active blocks on physical DISK providers.
    let mut live_disks: BTreeSet<String> = BTreeSet::new();
    for src in &active.live_root_sources {
        live_disks.extend(resolve_backing_disks(
            src,
            &providers_by_id,
            &provider_ids_by_name,
            &geoms_by_id,
        ));
    }

    let mut mounted_disks: HashMap<String, String> = HashMap::new();
    let mut mounted_parts: HashMap<String, String> = HashMap::new();
    for (src, mp) in &active.active_mounts {
        let clean = strip_dev_prefix(src).to_string();
        mounted_parts.insert(clean.clone(), mp.clone());
        for disk in resolve_backing_disks(
            &clean,
            &providers_by_id,
            &provider_ids_by_name,
            &geoms_by_id,
        ) {
            mounted_disks.entry(disk).or_insert_with(|| mp.clone());
        }
    }

    let mut swap_disks: BTreeSet<String> = BTreeSet::new();
    let mut swap_parts: BTreeSet<String> = BTreeSet::new();
    for sw in &active.active_swaps {
        let clean = strip_dev_prefix(sw).to_string();
        swap_parts.insert(clean.clone());
        swap_disks.extend(resolve_backing_disks(
            &clean,
            &providers_by_id,
            &provider_ids_by_name,
            &geoms_by_id,
        ));
    }

    let mut zpool_disks: HashMap<String, String> = HashMap::new();
    for (vdev, pool) in &active.imported_zpools {
        for disk in resolve_backing_disks(
            vdev,
            &providers_by_id,
            &provider_ids_by_name,
            &geoms_by_id,
        ) {
            zpool_disks.entry(disk).or_insert_with(|| pool.clone());
        }
    }

    // Index PART geoms by their parent DISK provider ID.
    let mut part_geoms_by_disk: HashMap<String, &GeomObject> = HashMap::new();
    for geom in geoms_by_id.values() {
        if geom.class_name == "PART" {
            for parent_ref in &geom.consumer_provider_refs {
                if let Some(parent_prov) = providers_by_id.get(parent_ref) {
                    if parent_prov.class_name == "DISK" {
                        part_geoms_by_disk.insert(parent_prov.id.clone(), geom);
                    }
                }
            }
        }
    }

    // Collect supported DISK providers.
    let mut disk_providers: Vec<&GeomProvider> = providers_by_id
        .values()
        .filter(|p| p.class_name == "DISK" && is_supported_disk_node(&p.name))
        .collect();
    disk_providers.sort_by(|a, b| a.name.cmp(&b.name));

    let mut disks = Vec::new();
    for dp in disk_providers {
        if disks.len() >= MAX_DISKS {
            break;
        }
        let logical = if dp.sectorsize == 0 { 512 } else { dp.sectorsize };
        let physical = if dp.stripesize >= logical {
            dp.stripesize
        } else {
            logical
        };
        let model = dp
            .config
            .get("descr")
            .map(|s| sanitize_ascii(s, 128))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dp.name.clone());
        let serial = dp
            .config
            .get("ident")
            .map(|s| sanitize_ascii(s, 128))
            .unwrap_or_default();
        let bus_path = dp
            .config
            .get("lunid")
            .or_else(|| dp.config.get("physpath"))
            .map(|s| sanitize_ascii(s, 128))
            .unwrap_or_else(|| format!("geom:{}", dp.name));
        let wwn = dp
            .config
            .get("lunid")
            .map(|s| sanitize_ascii(s, 64))
            .filter(|s| !s.is_empty());

        let (table_kind, mut partitions) = match part_geoms_by_disk.get(&dp.id) {
            Some(pg) => {
                let kind = match pg.scheme.as_deref() {
                    Some("GPT") => PartitionTableKind::Gpt,
                    Some("MBR") => PartitionTableKind::Mbr,
                    Some(_) => PartitionTableKind::Unknown,
                    None => PartitionTableKind::Unknown,
                };
                let mut parts = Vec::new();
                for pid in &pg.provider_ids {
                    if parts.len() >= MAX_PARTITIONS_PER_DISK {
                        break;
                    }
                    let Some(pp) = providers_by_id.get(pid) else {
                        continue;
                    };
                    let index = pp
                        .config
                        .get("index")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                    let offset_bytes = pp
                        .config
                        .get("offset")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let size_bytes = pp
                        .config
                        .get("length")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(pp.mediasize);
                    let part_type = pp
                        .config
                        .get("type")
                        .cloned()
                        .unwrap_or_else(|| "unknown".into());
                    let rawtype = pp.config.get("rawtype").map(|s| s.as_str());
                    let label = pp
                        .config
                        .get("label")
                        .map(|s| sanitize_ascii(s, 64))
                        .filter(|s| !s.is_empty() && s != "(null)");

                    let is_efi = part_type.eq_ignore_ascii_case("efi")
                        || rawtype.is_some_and(|r| {
                            r.eq_ignore_ascii_case("c12a7328-f81f-11d2-ba4b-00a0c93ec93b")
                        });
                    let header = inspector.read_header(&pp.name);
                    let esp_probe = if is_efi {
                        Some(inspector.inspect_esp(&pp.name))
                    } else {
                        None
                    };
                    let detected_os = detect_os_from_header(
                        &part_type,
                        rawtype,
                        label.as_deref(),
                        header.as_deref(),
                        esp_probe.as_ref(),
                    );
                    let mounted_at = mounted_parts.get(&pp.name).cloned();
                    let active_swap = swap_parts.contains(&pp.name);
                    parts.push(PartitionInfo {
                        index,
                        dev_node: pp.name.clone(),
                        label,
                        part_type,
                        offset_bytes,
                        size_bytes,
                        detected_os,
                        mounted_at,
                        active_swap,
                    });
                }
                parts.sort_by_key(|p| p.offset_bytes);
                (kind, parts)
            }
            None => (PartitionTableKind::Empty, Vec::new()),
        };

        // Ensure mounted_at is also reflected if a GPT label mount matched this partition.
        for p in &mut partitions {
            if p.mounted_at.is_none() {
                if let Some(lbl) = &p.label {
                    let gpt_path = format!("gpt/{lbl}");
                    if let Some(mp) = mounted_parts.get(&gpt_path) {
                        p.mounted_at = Some(mp.clone());
                    }
                }
            }
        }

        let free_regions = compute_free_regions(dp.mediasize, &partitions);

        // Priority order for blocking: LiveMedia > ImportedZpool > ActiveSwap > ActiveMount
        let blocked_reason = if live_disks.contains(&dp.name) {
            Some(BlockReason::LiveMedia)
        } else if let Some(pool) = zpool_disks.get(&dp.name) {
            Some(BlockReason::ImportedZpool(pool.clone()))
        } else if swap_disks.contains(&dp.name) {
            Some(BlockReason::ActiveSwap)
        } else if let Some(mp) = mounted_disks.get(&dp.name) {
            Some(BlockReason::ActiveMount(mp.clone()))
        } else {
            None
        };

        let is_removable = dp.name.starts_with("da") || dp.name.starts_with("mmcsd");

        disks.push(DiskInfo {
            identity: DiskIdentity {
                dev_node: dp.name.clone(),
                bus_path,
                model,
                serial,
                wwn_or_eui64: wwn,
                size_bytes: dp.mediasize,
                logical_sector_size: logical,
                physical_sector_size: physical,
                generation,
            },
            table_kind,
            partitions,
            free_regions,
            blocked_reason,
            is_removable,
        });
    }

    Ok(DiskList { generation, disks })
}

/// FreeBSD-native GEOM disk probe implementation.
pub struct BsdDiskProbe;

impl DiskProbe for BsdDiskProbe {
    fn list_disks(&self, generation: u64) -> Result<DiskList, String> {
        #[cfg(target_os = "freebsd")]
        {
            freebsd_impl::list_disks_freebsd(generation)
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            MockDiskProbe::default_dual_disk().list_disks(generation)
        }
    }
}

#[cfg(target_os = "freebsd")]
mod freebsd_impl {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io::Read;
    use std::process::Command;

    struct ReadOnlyDevInspector;

    impl PartitionInspector for ReadOnlyDevInspector {
        fn read_header(&self, dev_node: &str) -> Option<Vec<u8>> {
            if conditor_proto::validate_part_dev_node(dev_node).is_err() {
                return None;
            }
            let path = format!("/dev/{dev_node}");
            let mut f = File::open(path).ok()?;
            let mut buf = vec![0u8; 128 * 1024];
            let mut read_total = 0usize;
            while read_total < buf.len() {
                match f.read(&mut buf[read_total..]) {
                    Ok(0) => break,
                    Ok(n) => read_total += n,
                    Err(_) => break,
                }
            }
            buf.truncate(read_total);
            Some(buf)
        }
    }

    fn sysctl_confxml() -> Result<String, String> {
        let cname = CString::new("kern.geom.confxml").map_err(|e| e.to_string())?;
        let mut len: usize = 0;
        // SAFETY: querying sysctl size with null oldp is safe.
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if r != 0 {
            return Err(format!(
                "sysctlbyname(kern.geom.confxml) size failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if len == 0 || len > MAX_GEOM_XML_BYTES {
            return Err(format!("kern.geom.confxml size {len} out of bounds"));
        }
        // Add slack in case topology grew slightly between calls.
        let alloc_len = len.saturating_add(65_536).min(MAX_GEOM_XML_BYTES);
        let mut buf = vec![0u8; alloc_len];
        let mut out_len = buf.len();
        // SAFETY: buf has `out_len` writable bytes.
        let r = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut out_len,
                std::ptr::null(),
                0,
            )
        };
        if r != 0 {
            return Err(format!(
                "sysctlbyname(kern.geom.confxml) read failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        buf.truncate(out_len);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf8(buf).map_err(|e| format!("non-UTF8 kern.geom.confxml: {e}"))
    }

    fn collect_active_state() -> ActiveSystemState {
        let mut st = ActiveSystemState::default();

        // Active mounts via getfsstat(2)
        // SAFETY: passing null buf queries mounted filesystem count.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count > 0 && count < 4096 {
            let n = count as usize;
            let mut stats: Vec<libc::statfs> = vec![
                // SAFETY: statfs is a C POD struct.
                unsafe { std::mem::zeroed() };
                n
            ];
            let bufsize = (n * std::mem::size_of::<libc::statfs>()) as libc::c_long;
            // SAFETY: stats has room for `n` statfs entries.
            let got = unsafe { libc::getfsstat(stats.as_mut_ptr(), bufsize, libc::MNT_NOWAIT) };
            if got > 0 {
                for s in &stats[..(got as usize).min(n)] {
                    // SAFETY: `f_mntfromname` is a kernel-populated NUL-terminated char array.
                    let from = unsafe { CStr::from_ptr(s.f_mntfromname.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    // SAFETY: `f_mntonname` is a kernel-populated NUL-terminated char array.
                    let on = unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    if on == "/" {
                        st.live_root_sources.push(from.clone());
                    }
                    if from.starts_with("/dev/") {
                        st.active_mounts.push((from, on));
                    }
                }
            }
        }

        // Active swap devices via `/sbin/swapinfo` (no shell interpolation)
        if let Ok(out) = Command::new("/usr/sbin/swapinfo").arg("-k").output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines().skip(1) {
                    if let Some(dev) = line.split_whitespace().next() {
                        if dev.starts_with("/dev/") && !dev.contains("zram") {
                            st.active_swaps.push(dev.to_string());
                        }
                    }
                }
            }
        }

        // Imported ZFS pools (non-fatal if ZFS absent)
        if let Ok(out) = Command::new("/sbin/zpool")
            .args(["list", "-H", "-o", "name"])
            .output()
        {
            if out.status.success() {
                let pools = String::from_utf8_lossy(&out.stdout);
                for pool in pools.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(st_out) = Command::new("/sbin/zpool")
                        .args(["status", "-P", pool])
                        .output()
                    {
                        if st_out.status.success() {
                            for line in String::from_utf8_lossy(&st_out.stdout).lines() {
                                if let Some(tok) = line.split_whitespace().next() {
                                    if tok.starts_with("/dev/") {
                                        st.imported_zpools
                                            .push((tok.to_string(), pool.to_string()));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        st
    }

    pub fn list_disks_freebsd(generation: u64) -> Result<DiskList, String> {
        let xml = sysctl_confxml()?;
        let active = collect_active_state();
        let inspector = ReadOnlyDevInspector;
        parse_geom_confxml(&xml, generation, &active, &inspector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MapInspector {
        headers: HashMap<String, Vec<u8>>,
        esps: HashMap<String, EspProbeResult>,
    }

    impl PartitionInspector for MapInspector {
        fn read_header(&self, dev_node: &str) -> Option<Vec<u8>> {
            self.headers.get(dev_node).cloned()
        }
        fn inspect_esp(&self, dev_node: &str) -> EspProbeResult {
            self.esps.get(dev_node).cloned().unwrap_or_default()
        }
    }

    const SAMPLE_GEOM_XML: &str = r#"<?xml version="1.0"?>
<mesh>
  <class id="0x1">
    <name>DISK</name>
    <geom id="0x10">
      <name>da0</name>
      <provider id="0x100">
        <name>da0</name>
        <mediasize>8589934592</mediasize>
        <sectorsize>512</sectorsize>
        <stripesize>512</stripesize>
        <config>
          <descr>SanDisk Ultra USB &amp; Live</descr>
          <ident>USB-LIVE-9999</ident>
        </config>
      </provider>
    </geom>
    <geom id="0x20">
      <name>nda0</name>
      <provider id="0x200">
        <name>nda0</name>
        <mediasize>137438953472</mediasize>
        <sectorsize>4096</sectorsize>
        <stripesize>4096</stripesize>
        <config>
          <descr>WD Black SN850X</descr>
          <ident>WDS128G-001</ident>
          <lunid>eui.001b448b49000001</lunid>
        </config>
      </provider>
    </geom>
    <geom id="0x30">
      <name>mmcsd0boot0</name>
      <provider id="0x300">
        <name>mmcsd0boot0</name>
        <mediasize>4194304</mediasize>
        <sectorsize>512</sectorsize>
      </provider>
    </geom>
  </class>
  <class id="0x2">
    <name>PART</name>
    <geom id="0x110">
      <name>da0</name>
      <config><scheme>GPT</scheme></config>
      <consumer id="0xc1"><provider ref="0x100"/></consumer>
      <provider id="0x101">
        <name>da0p2</name>
        <mediasize>4294967296</mediasize>
        <sectorsize>512</sectorsize>
        <config>
          <index>2</index>
          <offset>1048576</offset>
          <length>4294967296</length>
          <type>freebsd-ufs</type>
          <label>atrium-live</label>
        </config>
      </provider>
    </geom>
    <geom id="0x210">
      <name>nda0</name>
      <config><scheme>GPT</scheme></config>
      <consumer id="0xc2"><provider ref="0x200"/></consumer>
      <provider id="0x201">
        <name>nda0p1</name>
        <mediasize>272629760</mediasize>
        <sectorsize>4096</sectorsize>
        <config>
          <index>1</index>
          <offset>1048576</offset>
          <length>272629760</length>
          <type>efi</type>
          <rawtype>c12a7328-f81f-11d2-ba4b-00a0c93ec93b</rawtype>
          <label>EFI</label>
        </config>
      </provider>
      <provider id="0x202">
        <name>nda0p2</name>
        <mediasize>16777216</mediasize>
        <sectorsize>4096</sectorsize>
        <config>
          <index>2</index>
          <offset>273678336</offset>
          <length>16777216</length>
          <type>ms-reserved</type>
        </config>
      </provider>
      <provider id="0x203">
        <name>nda0p3</name>
        <mediasize>64424509440</mediasize>
        <sectorsize>4096</sectorsize>
        <config>
          <index>3</index>
          <offset>290455552</offset>
          <length>64424509440</length>
          <type>ms-basic-data</type>
        </config>
      </provider>
    </geom>
  </class>
  <class id="0x3">
    <name>LABEL</name>
    <geom id="0x120">
      <name>da0p2</name>
      <consumer id="0xc3"><provider ref="0x101"/></consumer>
      <provider id="0x102">
        <name>gpt/atrium-live</name>
        <mediasize>4294967296</mediasize>
        <sectorsize>512</sectorsize>
      </provider>
    </geom>
  </class>
</mesh>
"#;

    #[test]
    fn geom_confxml_walks_live_usb_chain_and_detects_bitlocker_and_free_space() {
        let mut headers = HashMap::new();
        let mut bitlocker_hdr = vec![0u8; 512];
        bitlocker_hdr[3..11].copy_from_slice(b"-FVE-FS-");
        headers.insert("nda0p3".to_string(), bitlocker_hdr);

        let mut esps = HashMap::new();
        esps.insert(
            "nda0p1".to_string(),
            EspProbeResult {
                has_microsoft_boot: true,
                has_atrium_boot: false,
                has_freebsd_boot: false,
                free_bytes: Some(200 * 1024 * 1024),
            },
        );
        let inspector = MapInspector { headers, esps };

        let active = ActiveSystemState {
            live_root_sources: vec!["/dev/gpt/atrium-live".into()],
            active_mounts: vec![("/dev/gpt/atrium-live".into(), "/".into())],
            active_swaps: vec![],
            imported_zpools: vec![],
        };

        let list = parse_geom_confxml(SAMPLE_GEOM_XML, 7, &active, &inspector).unwrap();
        assert_eq!(list.generation, 7);
        // mmcsd0boot0 must be excluded!
        assert_eq!(list.disks.len(), 2);

        let usb = list.disks.iter().find(|d| d.identity.dev_node == "da0").unwrap();
        assert_eq!(usb.blocked_reason, Some(BlockReason::LiveMedia));
        assert_eq!(usb.identity.model, "SanDisk Ultra USB & Live");
        assert_eq!(usb.identity.serial, "USB-LIVE-9999");
        assert!(usb.is_removable);

        let nvme = list.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        assert_eq!(nvme.blocked_reason, None);
        assert_eq!(nvme.identity.logical_sector_size, 4096);
        assert_eq!(nvme.table_kind, PartitionTableKind::Gpt);
        assert_eq!(nvme.partitions.len(), 3);
        assert_eq!(
            nvme.partitions[0].detected_os,
            DetectedOs::EfiSystemPartition {
                has_microsoft_boot: true,
                has_atrium_boot: false,
                has_freebsd_boot: false,
                free_bytes: Some(200 * 1024 * 1024),
            }
        );
        assert_eq!(nvme.partitions[1].detected_os, DetectedOs::WindowsMsr);
        assert_eq!(
            nvme.partitions[2].detected_os,
            DetectedOs::Windows {
                bitlocker: true,
                fast_startup_dirty: false,
            }
        );
        // Trailing ~63 GiB unallocated free region discovered
        assert_eq!(nvme.free_regions.len(), 1);
        assert!(nvme.free_regions[0].size_bytes > 60 * 1024 * 1024 * 1024);
    }

    #[test]
    fn os_header_detection_covers_luks_ext4_btrfs_zfs_and_winre() {
        let mut luks = vec![0u8; 64];
        luks[0..6].copy_from_slice(b"LUKS\xba\xbe");
        assert_eq!(
            detect_os_from_header("linux-data", None, None, Some(&luks), None),
            DetectedOs::Linux {
                fs: "luks".into(),
                luks: true,
            }
        );

        let mut ext4 = vec![0u8; 2048];
        ext4[1080] = 0x53;
        ext4[1081] = 0xEF;
        assert_eq!(
            detect_os_from_header("linux-data", None, None, Some(&ext4), None),
            DetectedOs::Linux {
                fs: "ext4".into(),
                luks: false,
            }
        );

        let mut btrfs = vec![0u8; 0x10050];
        btrfs[0x10040..0x10048].copy_from_slice(b"_BHRfS_M");
        assert_eq!(
            detect_os_from_header("linux-data", None, None, Some(&btrfs), None),
            DetectedOs::Linux {
                fs: "btrfs".into(),
                luks: false,
            }
        );

        assert_eq!(
            detect_os_from_header("freebsd-zfs", None, None, None, None),
            DetectedOs::FreeBsd { fs: "zfs".into() }
        );
        assert_eq!(
            detect_os_from_header("ms-recovery", None, None, None, None),
            DetectedOs::WindowsRecovery
        );
    }

    #[test]
    fn hostile_xml_depth_and_malformed_tags_fail_cleanly() {
        let deep = "<a>".repeat(MAX_XML_DEPTH + 4) + &"</a>".repeat(MAX_XML_DEPTH + 4);
        assert!(parse_xml_bounded(&deep).is_err());
        assert!(parse_xml_bounded("<mesh><unclosed></mesh>").is_err());
    }
}
