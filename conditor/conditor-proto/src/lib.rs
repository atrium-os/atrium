//! Conditor installer wire protocol (`CLASS_INSTALLER = 22`).
//!
//! Defines all typed RPC requests, responses, streaming installation progress
//! events, bounded framing helpers over `aqueduct`, and host-side plan
//! invariant validators shared by `conditord`, `atrium-install`, and
//! `atrium-install-tui` (`docs/spec/conditor.md` §3).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod framing;
pub mod validate;

use serde::{Deserialize, Serialize};

pub use aqueduct::classes::CLASS_INSTALLER as CLASS;
pub use framing::{
    decode_frame, encode_frame, recv_event_or_response, recv_request, recv_response, send_event,
    send_request, send_response, IncomingFrame,
};
pub use validate::{
    compute_plan_hash, is_supported_disk_node, validate_color_token, validate_dev_node,
    validate_gpt_label, validate_hostname, validate_keymap, validate_part_dev_node,
    validate_payload_path, validate_persona_name, validate_plan_invariants, validate_timezone,
    validate_username,
};

/// Default privileged daemon Unix socket path on live media (`0660 root:_installer`).
pub const DEFAULT_SOCKET_PATH: &str = "/atrium/sockets/installer/conditord.sock";

/// Default live-media marker file; `conditord` refuses to run on an installed OS.
pub const DEFAULT_LIVE_MARKER: &str = "/etc/atrium/live-media.marker";

/// Default base release payload directory on live media.
pub const DEFAULT_PAYLOAD_DIR: &str = "/atrium/install-payload";

/// Maximum wire payload size for `CLASS_INSTALLER` messages (256 KiB).
pub const MAX_FRAME_BYTES: usize = 262_144;
pub const MAX_INSTALLER_FRAME_BYTES: usize = MAX_FRAME_BYTES;

/// Hard bounds on collection counts and string lengths from any peer.
pub const MAX_DISKS: usize = 64;
pub const MAX_PARTITIONS_PER_DISK: usize = 128;
pub const MAX_FREE_REGIONS_PER_DISK: usize = 128;
pub const MAX_PLANNED_PARTITIONS: usize = 32;
pub const MAX_GPUS: usize = 16;
pub const MAX_HID_DEVICES: usize = 64;
pub const MAX_NICS: usize = 32;
pub const MAX_AUDIO_DEVICES: usize = 32;
pub const MAX_PCR_BANKS: usize = 16;
pub const MAX_WARNINGS: usize = 64;
pub const MAX_ERRORS: usize = 64;
pub const MAX_LOG_LINES_PER_EVENT: usize = 64;
pub const MAX_STR_LEN: usize = 256;
pub const MAX_LOG_LINE_LEN: usize = 512;

/// Partitioning and alignment invariants (`docs/spec/conditor.md` §5).
pub const ALIGNMENT_BYTES: u64 = 1024 * 1024; // 1 MiB
pub const MIN_ESP_NEW_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB
pub const MIN_ESP_SHARED_FREE_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
pub const BIOS_BOOT_PART_BYTES: u64 = 512 * 1024; // 512 KiB
pub const BIOS_UFS_BOOT_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB
pub const MIN_ROOT_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
pub const MBR_MAX_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024 * 1024; // 2 TiB
pub const GPT_USABLE_OVERHEAD_BYTES: u64 = 2 * 1024 * 1024; // 1 MiB start + 1 MiB backup GPT slack
/// Minimum disk size for default 5-partition UEFI A/B layout (ESP + /boot + Root A + Root B + /var data + GPT slack).
pub const MIN_AB_ROOTS_DISK_BYTES: u64 =
    GPT_USABLE_OVERHEAD_BYTES + MIN_ESP_NEW_BYTES + BIOS_UFS_BOOT_BYTES + MIN_ROOT_BYTES * 3;
pub const ARM_TTL_SECS: u64 = 60;

/// Returns whether GuidedErase should default to 5-partition A/B roots for this layout and disk size.
pub const fn default_enable_ab_roots_for_disk(
    boot_layout: BootLayout,
    disk_size_bytes: u64,
    zram_geli_backing_bytes: Option<u64>,
) -> bool {
    let backing = match zram_geli_backing_bytes {
        Some(b) => b,
        None => 0,
    };
    matches!(boot_layout, BootLayout::UefiGpt)
        && disk_size_bytes >= MIN_AB_ROOTS_DISK_BYTES.saturating_add(backing)
}

/// Aqueduct `CLASS_INSTALLER = 22` opcodes.
pub mod op {
    pub const PROBE_HARDWARE: u16 = 1;
    pub const LIST_DISKS: u16 = 2;
    pub const VALIDATE_PLAN: u16 = 3;
    pub const ARM_INSTALL: u16 = 4;
    pub const EXECUTE_INSTALL: u16 = 5;
    pub const CANCEL_INSTALL: u16 = 6;
    pub const GET_STATUS: u16 = 7;
    pub const REBOOT: u16 = 8;
    /// Asynchronous progress event streamed during `EXECUTE_INSTALL`.
    pub const EVENT: u16 = 0x80;
}

/// Machine-readable protocol and daemon error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    MalformedFrame,
    FrameTooLarge,
    Unauthorized,
    NotLiveMedia,
    InvalidPlan,
    DiskBlocked,
    DiskTopologyChanged,
    InvalidArmToken,
    ArmTokenExpired,
    ConfirmationMismatch,
    InstallInProgress,
    NoInstallRunning,
    CannotCancelInStage,
    InstallFailed,
    IoError,
    UnsupportedOperation,
}

/// Structured wire error returned to installer clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtoError {
    pub code: ErrorCode,
    pub message: String,
}

/// Return the largest UTF-8 character boundary `<= max_bytes` in `s`.
pub(crate) fn truncate_utf8_end(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return s.len();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

impl ProtoError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let mut msg = message.into();
        let end = truncate_utf8_end(&msg, MAX_LOG_LINE_LEN);
        msg.truncate(end);
        Self { code, message: msg }
    }
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProtoError {}

// ── Hardware Probe Types ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirmwareKind {
    Uefi,
    Bios,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareInfo {
    pub boot_method: FirmwareKind,
    pub secure_boot: bool,
    pub setup_mode: bool,
}

/// TPM 2.0 security tier per `docs/spec/tpm-boot.md` §3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TpmTier {
    /// Tier T: TPM 2.0 + Atrium Secure Boot.
    T,
    /// Tier M: TPM 2.0 measured boot (without Atrium Secure Boot).
    M,
    /// Tier N: No usable TPM 2.0 (absent or known-bad firmware).
    N,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TpmInfo {
    pub present: bool,
    pub tier: TpmTier,
    pub interface: String,
    pub manufacturer: String,
    pub firmware_version: String,
    pub known_bad: bool,
    pub pcr_banks: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootFbSource {
    Unknown,
    EfiFb,
    VbeFb,
    SimpleFb,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub bootfb_available: bool,
    pub source: BootFbSource,
    pub width: u32,
    pub height: u32,
    pub bpp: u32,
    pub stride: u32,
    pub pixel_format: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchedGpuDriver {
    AtriumGpuAmd,
    AtriumVirtioGpu,
    BootFbOnly,
}

impl MatchedGpuDriver {
    pub const fn as_hardware_toml_str(self) -> &'static str {
        match self {
            MatchedGpuDriver::AtriumGpuAmd => "atrium_gpu_amd",
            MatchedGpuDriver::AtriumVirtioGpu => "atrium_virtio_gpu",
            MatchedGpuDriver::BootFbOnly => "none",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub pci_loc: String,
    pub vendor_id: u16,
    pub device_id: u16,
    pub name: String,
    pub matched_driver: MatchedGpuDriver,
    pub trial_eligible: bool,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HidKind {
    Keyboard,
    Mouse,
    Touchpad,
    Touchscreen,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidDeviceInfo {
    pub dev_node: String,
    pub name: String,
    pub kind: HidKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NicKind {
    Ethernet,
    Wifi,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NicInfo {
    pub name: String,
    pub kind: NicKind,
    pub link_up: bool,
    pub driver: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub driver: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryInfo {
    pub present: bool,
    pub percent: Option<u8>,
    pub charging: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareReport {
    pub arch: String,
    pub firmware: FirmwareInfo,
    pub tpm: TpmInfo,
    pub display: DisplayInfo,
    pub gpus: Vec<GpuInfo>,
    pub hid_devices: Vec<HidDeviceInfo>,
    pub nics: Vec<NicInfo>,
    pub audio_devices: Vec<AudioDeviceInfo>,
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub ram_bytes: u64,
    pub battery: BatteryInfo,
}

// ── Disk & Partition Inventory Types ────────────────────────────────────────

/// Immutable physical disk identity bound to an armed install plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskIdentity {
    /// Device node name, e.g. `"nda0"` (validated `^[a-z]+[0-9]+$`).
    pub dev_node: String,
    /// Bus/GEOM location path (e.g. `"pci0:1:0:0"`).
    pub bus_path: String,
    /// Sanitized ASCII model string.
    pub model: String,
    /// Serial number from `DIOCGIDENT` / GEOM `ident`.
    pub serial: String,
    /// Optional WWN or NVMe EUI-64 hex string.
    pub wwn_or_eui64: Option<String>,
    /// Total disk capacity in bytes.
    pub size_bytes: u64,
    /// Logical sector size in bytes (512 or 4096).
    pub logical_sector_size: u32,
    /// Physical sector / stripe size in bytes (512 or 4096).
    pub physical_sector_size: u32,
    /// Monotonic GEOM snapshot generation observed by `conditord`.
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockReason {
    LiveMedia,
    ActiveMount(String),
    ActiveSwap,
    ImportedZpool(String),
    UnsupportedDevice(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionTableKind {
    Gpt,
    Mbr,
    Empty,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetectedOs {
    Windows {
        bitlocker: bool,
        fast_startup_dirty: bool,
    },
    WindowsMsr,
    WindowsRecovery,
    EfiSystemPartition {
        has_microsoft_boot: bool,
        has_atrium_boot: bool,
        has_freebsd_boot: bool,
        free_bytes: Option<u64>,
    },
    Linux {
        fs: String,
        luks: bool,
    },
    FreeBsd {
        fs: String,
    },
    AtriumTessera,
    Swap,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionInfo {
    pub index: u32,
    pub dev_node: String,
    pub label: Option<String>,
    pub part_type: String,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub detected_os: DetectedOs,
    pub mounted_at: Option<String>,
    pub active_swap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeRegion {
    pub offset_bytes: u64,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    pub identity: DiskIdentity,
    pub table_kind: PartitionTableKind,
    pub partitions: Vec<PartitionInfo>,
    pub free_regions: Vec<FreeRegion>,
    pub blocked_reason: Option<BlockReason>,
    pub is_removable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskList {
    pub generation: u64,
    pub disks: Vec<DiskInfo>,
}

// ── Install Planning & Execution Types ──────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootLayout {
    UefiGpt,
    BiosGpt { set_active_pmbr: bool },
    BiosMbr,
}

impl BootLayout {
    pub const fn as_hardware_toml_str(self) -> &'static str {
        match self {
            BootLayout::UefiGpt => "uefi",
            BootLayout::BiosGpt { .. } => "bios-gpt",
            BootLayout::BiosMbr => "bios-mbr",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlannedPartitionRole {
    /// EFI System Partition. `format == true` is permitted ONLY for fresh ESPs.
    EfiSystem { format: bool },
    /// 512 KiB `freebsd-boot` partition for Legacy BIOS + GPT (`gptboot`).
    BiosBoot,
    /// 512 MiB UFS `/boot` partition for Legacy BIOS (GPT or MBR).
    UfsBoot,
    /// Atrium Tessera root filesystem partition (or Slot A when A/B roots enabled).
    TesseraRoot,
    /// Inactive/standby Atrium Tessera Slot B root filesystem partition.
    TesseraRootB,
    /// Persistent Atrium Tessera `/var` data partition shared across A/B roots.
    TesseraData,
    /// Optional cold-page backing partition wired strictly as GELI one-time `.eli`.
    ZramBackingGeli,
    /// Existing partition kept untouched on disk.
    PreserveExisting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedPartition {
    pub role: PlannedPartitionRole,
    pub label: Option<String>,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub existing_dev: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionStrategy {
    /// Wipe the entire target disk and lay out clean Atrium partitions.
    GuidedErase { boot_layout: BootLayout },
    /// Install into unallocated space alongside existing OSes, reusing existing ESP untouched.
    DualBootAlongside {
        existing_esp_dev: String,
        offset_bytes: u64,
        size_bytes: u64,
        preserve_boot_order: bool,
        boot_next_once: bool,
    },
    /// Explicit partition layout validated against all alignment/ESP/safety invariants.
    Custom {
        boot_layout: BootLayout,
        partitions: Vec<PlannedPartition>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkPersonaConfig {
    pub name: String,
    pub color_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAccountConfig {
    pub username: String,
    pub full_name: String,
    pub hostname: String,
    pub timezone: String,
    pub keymap: String,
    pub use_24h_clock: bool,
    pub work_persona: Option<WorkPersonaConfig>,
    pub enable_scratch_workspace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FdeMode {
    None,
    TpmUnattended,
    TpmPin,
    Passphrase,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct FdePlan {
    #[zeroize(skip)]
    pub mode: FdeMode,
    pub enc_suite: u8,
    pub passphrase: Option<String>,
    pub pin: Option<String>,
    pub require_root_fde: bool,
    pub enable_data_fde: bool,
}

impl std::fmt::Debug for FdePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FdePlan")
            .field("mode", &self.mode)
            .field("enc_suite", &self.enc_suite)
            .field("has_passphrase", &self.passphrase.is_some())
            .field("has_pin", &self.pin.is_some())
            .field("require_root_fde", &self.require_root_fde)
            .field("enable_data_fde", &self.enable_data_fde)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPlan {
    pub target_disk: DiskIdentity,
    pub strategy: PartitionStrategy,
    pub account: UserAccountConfig,
    pub enable_gpu_trial: bool,
    /// Optional GELI one-time encrypted `atrium_zram` cold-page backing size.
    pub zram_geli_backing_bytes: Option<u64>,
    /// Optional validated payload source directory (defaults to `/atrium/install-payload`).
    pub payload_source: Option<String>,
    /// Provision 5-partition A/B layout (`ESP`, `/boot`, `root-a`, `root-b`, `data` `/var`).
    #[serde(default = "default_true")]
    pub enable_ab_roots: bool,
    /// Optional native Tessera Full Disk Encryption configuration (`docs/spec/tessera-fde.md`).
    #[serde(default)]
    pub fde: Option<FdePlan>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanWarning {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanValidation {
    pub valid: bool,
    pub boot_layout: BootLayout,
    pub root_gpt_label: String,
    pub boot_gpt_label: Option<String>,
    #[serde(default)]
    pub root_b_gpt_label: Option<String>,
    #[serde(default)]
    pub data_gpt_label: Option<String>,
    pub layout_preview: Vec<PlannedPartition>,
    pub destructive_targets: Vec<String>,
    pub warnings: Vec<PlanWarning>,
    pub errors: Vec<String>,
    pub plan_hash: [u8; 32],
    pub required_confirmation: String,
    pub preserves_microsoft_efi: bool,
    pub zram_only_swap: bool,
    pub dumpdev_disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmGrant {
    pub arm_token: [u8; 32],
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstallStage {
    PreflightVerify,
    PartitionAndFormat,
    UnpackAndConfigure,
    SyncAndFsck,
    StageBootloader,
    RegisterBootEntry,
}

impl InstallStage {
    pub const fn index(self) -> u8 {
        match self {
            InstallStage::PreflightVerify => 1,
            InstallStage::PartitionAndFormat => 2,
            InstallStage::UnpackAndConfigure => 3,
            InstallStage::SyncAndFsck => 4,
            InstallStage::StageBootloader => 5,
            InstallStage::RegisterBootEntry => 6,
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            InstallStage::PreflightVerify => "Pre-flight verification",
            InstallStage::PartitionAndFormat => "Partition and format target",
            InstallStage::UnpackAndConfigure => "Unpack base OS and configure target",
            InstallStage::SyncAndFsck => "Sync, unmount, and verify Tessera filesystem",
            InstallStage::StageBootloader => "Stage bootloader",
            InstallStage::RegisterBootEntry => "Register boot entry",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstallState {
    Idle,
    Running,
    Completed,
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallProgress {
    pub stage: InstallStage,
    pub stage_index: u8,
    pub total_stages: u8,
    pub percent: u8,
    pub state: InstallState,
    pub message: String,
    pub log_lines: Vec<String>,
    pub error: Option<String>,
    /// Single-display 6x5 Crockford recovery code emitted only at completion when FDE is active.
    #[serde(default)]
    pub recovery_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CancelResult {
    Cancelled,
    Deferred,
    CannotCancelInStage,
    NotRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RebootMode {
    Normal,
    SafeGraphics,
    FirmwareSetup,
    PowerOff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub state: InstallState,
    pub current_stage: Option<InstallStage>,
    pub percent: u8,
    pub armed_plan_hash: Option<[u8; 32]>,
    pub dry_run: bool,
    pub recent_logs: Vec<String>,
}

// ── Top-Level Wire Enums ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    ProbeHardware,
    ListDisks,
    ValidatePlan(InstallPlan),
    ArmInstall {
        plan_hash: [u8; 32],
        confirmation_phrase: String,
    },
    ExecuteInstall {
        arm_token: [u8; 32],
    },
    CancelInstall,
    GetStatus,
    Reboot {
        eject_hint: bool,
    },
}

impl Request {
    pub const fn opcode(&self) -> u16 {
        match self {
            Request::ProbeHardware => op::PROBE_HARDWARE,
            Request::ListDisks => op::LIST_DISKS,
            Request::ValidatePlan(_) => op::VALIDATE_PLAN,
            Request::ArmInstall { .. } => op::ARM_INSTALL,
            Request::ExecuteInstall { .. } => op::EXECUTE_INSTALL,
            Request::CancelInstall => op::CANCEL_INSTALL,
            Request::GetStatus => op::GET_STATUS,
            Request::Reboot { .. } => op::REBOOT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Hardware(HardwareReport),
    Disks(DiskList),
    Plan(PlanValidation),
    Armed(ArmGrant),
    InstallStarted,
    Cancel(CancelResult),
    Status(DaemonStatus),
    Ack,
    Error(ProtoError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Progress(InstallProgress),
}
