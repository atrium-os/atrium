//! Installer backend abstraction: live `conditord` IPC (`CLASS_INSTALLER = 22`)
//! and rich in-process `MockBackend` for `--demo` showcase & headless UI tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aqueduct::Connection;
use conditor_proto::{
    recv_event_or_response, recv_response, send_request, validate_plan_invariants, ArmGrant,
    AudioDeviceInfo, BatteryInfo, BlockReason, BootFbSource, CancelResult, DaemonStatus,
    DetectedOs, DiskIdentity, DiskInfo, DiskList, DisplayInfo, Event, FirmwareInfo, FirmwareKind,
    FreeRegion, GpuInfo, HardwareReport, HidDeviceInfo, HidKind, IncomingFrame, InstallPlan,
    InstallProgress, InstallStage, InstallState, MatchedGpuDriver, NicInfo, NicKind, PartitionInfo,
    PartitionTableKind, PlanValidation, Request, Response, TpmInfo, TpmTier, ARM_TTL_SECS,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_STREAM_EVENTS: usize = 512;

/// Non-blocking stream of installation progress updates from `ExecuteInstall`.
pub struct InstallStream {
    rx: Receiver<Result<InstallProgress, String>>,
    closed: bool,
}

impl InstallStream {
    pub fn from_receiver(rx: Receiver<Result<InstallProgress, String>>) -> Self {
        Self { rx, closed: false }
    }

    /// Drains all currently queued progress events without blocking the UI thread.
    pub fn poll_all(&mut self) -> Vec<Result<InstallProgress, String>> {
        let mut out = Vec::new();
        if self.closed {
            return out;
        }
        loop {
            match self.rx.try_recv() {
                Ok(item) => {
                    let done = match &item {
                        Ok(p) => matches!(
                            p.state,
                            InstallState::Completed
                                | InstallState::Failed(_)
                                | InstallState::Cancelled
                        ),
                        Err(_) => true,
                    };
                    out.push(item);
                    if done {
                        self.closed = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.closed = true;
                    break;
                }
            }
        }
        out
    }

    /// Waits up to `timeout` for the next event (used by tests).
    pub fn recv_timeout(&mut self, timeout: Duration) -> Option<Result<InstallProgress, String>> {
        if self.closed {
            return None;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(item) => {
                let done = match &item {
                    Ok(p) => matches!(
                        p.state,
                        InstallState::Completed
                            | InstallState::Failed(_)
                            | InstallState::Cancelled
                    ),
                    Err(_) => true,
                };
                if done {
                    self.closed = true;
                }
                Some(item)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.closed = true;
                None
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

/// Privileged installer service contract (`conditord` IPC or in-process mock).
pub trait InstallerBackend: Send + Sync {
    fn probe_hardware(&self) -> Result<HardwareReport, String>;
    fn list_disks(&self) -> Result<DiskList, String>;
    fn validate_plan(&self, plan: InstallPlan) -> Result<PlanValidation, String>;
    fn arm_install(
        &self,
        plan_hash: [u8; 32],
        confirmation_phrase: String,
    ) -> Result<ArmGrant, String>;
    fn start_install(&self, arm_token: [u8; 32]) -> Result<InstallStream, String>;
    fn cancel_install(&self) -> Result<CancelResult, String>;
    fn get_status(&self) -> Result<DaemonStatus, String>;
    fn reboot(&self, eject_hint: bool) -> Result<(), String>;
    fn is_demo(&self) -> bool {
        false
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Live IPC Backend (`CLASS_INSTALLER = 22` over `aqueduct::Connection`)
// ────────────────────────────────────────────────────────────────────────────

pub struct IpcBackend {
    socket_path: PathBuf,
    conn: Mutex<Option<Connection>>,
}

impl IpcBackend {
    pub fn connect(socket_path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = socket_path.into();
        let conn = Self::open_conn(&path)?;
        Ok(Self {
            socket_path: path,
            conn: Mutex::new(Some(conn)),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn open_conn(path: &Path) -> Result<Connection, String> {
        let mut conn = Connection::connect(path)
            .map_err(|e| format!("failed to connect to {}: {e}", path.display()))?;
        conn.set_cache_cap(0);
        conn.set_read_timeout(Some(RPC_TIMEOUT))
            .map_err(|e| format!("failed to set socket read timeout: {e}"))?;
        Ok(conn)
    }

    fn call(&self, req: &Request) -> Result<Response, String> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| "IPC connection lock poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(Self::open_conn(&self.socket_path)?);
        }
        let Some(conn) = guard.as_mut() else {
            return Err("IPC connection unavailable".into());
        };
        if let Err(e) = conn.set_read_timeout(Some(RPC_TIMEOUT)) {
            *guard = None;
            return Err(format!("failed to configure timeout: {e}"));
        }
        if let Err(e) = send_request(conn, req) {
            *guard = None;
            return Err(format!("send request failed: {e}"));
        }
        match recv_response(conn) {
            Ok(Response::Error(err)) => Err(err.to_string()),
            Ok(resp) => Ok(resp),
            Err(e) => {
                *guard = None;
                Err(e.to_string())
            }
        }
    }
}

impl InstallerBackend for IpcBackend {
    fn probe_hardware(&self) -> Result<HardwareReport, String> {
        match self.call(&Request::ProbeHardware)? {
            Response::Hardware(hw) => Ok(hw),
            other => Err(format!("unexpected response to ProbeHardware: {other:?}")),
        }
    }

    fn list_disks(&self) -> Result<DiskList, String> {
        match self.call(&Request::ListDisks)? {
            Response::Disks(list) => Ok(list),
            other => Err(format!("unexpected response to ListDisks: {other:?}")),
        }
    }

    fn validate_plan(&self, plan: InstallPlan) -> Result<PlanValidation, String> {
        match self.call(&Request::ValidatePlan(plan))? {
            Response::Plan(pv) => Ok(pv),
            other => Err(format!("unexpected response to ValidatePlan: {other:?}")),
        }
    }

    fn arm_install(
        &self,
        plan_hash: [u8; 32],
        confirmation_phrase: String,
    ) -> Result<ArmGrant, String> {
        match self.call(&Request::ArmInstall {
            plan_hash,
            confirmation_phrase,
        })? {
            Response::Armed(grant) => Ok(grant),
            other => Err(format!("unexpected response to ArmInstall: {other:?}")),
        }
    }

    fn start_install(&self, arm_token: [u8; 32]) -> Result<InstallStream, String> {
        // Dedicated connection for the streaming install so CancelInstall / GetStatus stay responsive.
        let mut conn = Self::open_conn(&self.socket_path)?;
        send_request(&mut conn, &Request::ExecuteInstall { arm_token })
            .map_err(|e| format!("failed to send ExecuteInstall: {e}"))?;
        match recv_response(&mut conn).map_err(|e| e.to_string())? {
            Response::InstallStarted => {}
            Response::Error(err) => return Err(err.to_string()),
            other => return Err(format!("unexpected response to ExecuteInstall: {other:?}")),
        }
        conn.set_read_timeout(Some(STREAM_TIMEOUT))
            .map_err(|e| format!("failed to set stream timeout: {e}"))?;

        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("conditor-stream".into())
            .spawn(move || {
                for _ in 0..MAX_STREAM_EVENTS {
                    match recv_event_or_response(&mut conn) {
                        Ok(IncomingFrame::Event(Event::Progress(p))) => {
                            let terminal = matches!(
                                p.state,
                                InstallState::Completed
                                    | InstallState::Failed(_)
                                    | InstallState::Cancelled
                            );
                            if tx.send(Ok(p)).is_err() || terminal {
                                break;
                            }
                        }
                        Ok(IncomingFrame::Response(Response::Error(err))) => {
                            let _ = tx.send(Err(err.to_string()));
                            break;
                        }
                        Ok(IncomingFrame::Response(other)) => {
                            let _ = tx.send(Err(format!(
                                "unexpected response during install stream: {other:?}"
                            )));
                            break;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string()));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn install stream thread: {e}"))?;

        Ok(InstallStream::from_receiver(rx))
    }

    fn cancel_install(&self) -> Result<CancelResult, String> {
        match self.call(&Request::CancelInstall)? {
            Response::Cancel(c) => Ok(c),
            other => Err(format!("unexpected response to CancelInstall: {other:?}")),
        }
    }

    fn get_status(&self) -> Result<DaemonStatus, String> {
        match self.call(&Request::GetStatus)? {
            Response::Status(st) => Ok(st),
            other => Err(format!("unexpected response to GetStatus: {other:?}")),
        }
    }

    fn reboot(&self, eject_hint: bool) -> Result<(), String> {
        match self.call(&Request::Reboot { eject_hint })? {
            Response::Ack => Ok(()),
            other => Err(format!("unexpected response to Reboot: {other:?}")),
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Rich In-Process Mock Backend (`--demo` & Headless UI Tests)
// ────────────────────────────────────────────────────────────────────────────

struct MockArmed {
    token: [u8; 32],
    expires_at: Instant,
    used: bool,
}

struct MockInner {
    hardware: HardwareReport,
    disks: DiskList,
    last_validation: Option<PlanValidation>,
    armed: Option<MockArmed>,
    status: DaemonStatus,
    reboot_requested: Option<bool>,
    fail_at_stage: Option<InstallStage>,
    step_delay: Duration,
    cancel_flag: Arc<AtomicBool>,
    token_seq: u64,
}

pub struct MockBackend {
    inner: Arc<Mutex<MockInner>>,
}

impl MockBackend {
    /// Realistic UEFI bare-metal/workstation fixture (RDNA4 GPU, TPM Tier M,
    /// blocked Live USB `da0`, dual-bootable 1 TiB NVMe `nda0` with Windows +
    /// BitLocker + shared ESP + unallocated space, and clean 512 GiB SATA `ada0`).
    pub fn demo_uefi() -> Self {
        let gib = 1024_u64 * 1024 * 1024;
        let mib = 1024_u64 * 1024;
        let hw = HardwareReport {
            arch: "amd64".into(),
            firmware: FirmwareInfo {
                boot_method: FirmwareKind::Uefi,
                secure_boot: false,
                setup_mode: true,
            },
            tpm: TpmInfo {
                present: true,
                tier: TpmTier::M,
                interface: "CRB".into(),
                manufacturer: "IFX".into(),
                firmware_version: "7.85".into(),
                known_bad: false,
                pcr_banks: vec!["SHA256".into()],
            },
            display: DisplayInfo {
                bootfb_available: true,
                source: BootFbSource::EfiFb,
                width: 1280,
                height: 720,
                bpp: 32,
                stride: 1280 * 4,
                pixel_format: "BGRX8888".into(),
            },
            gpus: vec![GpuInfo {
                pci_loc: "pci0:3:0:0".into(),
                vendor_id: 0x1002,
                device_id: 0x7550,
                name: "AMD Radeon AI PRO R9700 (RDNA4)".into(),
                matched_driver: MatchedGpuDriver::AtriumGpuAmd,
                trial_eligible: true,
                note: "Safe Graphics active now; native atrium_gpu_amd trial armed for first boot"
                    .into(),
            }],
            hid_devices: vec![
                HidDeviceInfo {
                    dev_node: "hidraw0".into(),
                    name: "Atrium USB Keyboard".into(),
                    kind: HidKind::Keyboard,
                },
                HidDeviceInfo {
                    dev_node: "hidraw1".into(),
                    name: "Precision Touchpad".into(),
                    kind: HidKind::Touchpad,
                },
            ],
            nics: vec![
                NicInfo {
                    name: "igc0".into(),
                    kind: NicKind::Ethernet,
                    link_up: true,
                    driver: "igc".into(),
                    note: "1000baseT full-duplex".into(),
                },
                NicInfo {
                    name: "wlan0".into(),
                    kind: NicKind::Wifi,
                    link_up: false,
                    driver: "none".into(),
                    note: "No supported Wi-Fi adapter detected — use Ethernet or continue offline"
                        .into(),
                },
            ],
            audio_devices: vec![AudioDeviceInfo {
                name: "pcm0".into(),
                driver: "snd_hda".into(),
                description: "HD Audio Analog Output".into(),
            }],
            cpu_model: "AMD Ryzen 9 9950X 16-Core".into(),
            cpu_cores: 16,
            ram_bytes: 32 * gib,
            battery: BatteryInfo {
                present: false,
                percent: None,
                charging: false,
            },
        };

        let disks = DiskList {
            generation: 1,
            disks: vec![
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "da0".into(),
                        bus_path: "usb0:1:2".into(),
                        model: "SanDisk Ultra Live USB".into(),
                        serial: "USB-LIVE-2026".into(),
                        wwn_or_eui64: None,
                        size_bytes: 16 * gib,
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
                        offset_bytes: mib,
                        size_bytes: 4 * gib,
                        detected_os: DetectedOs::AtriumTessera,
                        mounted_at: Some("/".into()),
                        active_swap: false,
                    }],
                    free_regions: Vec::new(),
                    blocked_reason: Some(BlockReason::LiveMedia),
                    is_removable: true,
                },
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "nda0".into(),
                        bus_path: "pci0:1:0:0".into(),
                        model: "Samsung 990 PRO 1TB NVMe".into(),
                        serial: "S73WNJ0W401928".into(),
                        wwn_or_eui64: Some("eui.002538b431b04928".into()),
                        size_bytes: 1024 * gib,
                        logical_sector_size: 4096,
                        physical_sector_size: 4096,
                        generation: 1,
                    },
                    table_kind: PartitionTableKind::Gpt,
                    partitions: vec![
                        PartitionInfo {
                            index: 1,
                            dev_node: "nda0p1".into(),
                            label: Some("EFI".into()),
                            part_type: "efi".into(),
                            offset_bytes: mib,
                            size_bytes: 512 * mib,
                            detected_os: DetectedOs::EfiSystemPartition {
                                has_microsoft_boot: true,
                                has_atrium_boot: false,
                                has_freebsd_boot: false,
                                free_bytes: Some(420 * mib),
                            },
                            mounted_at: None,
                            active_swap: false,
                        },
                        PartitionInfo {
                            index: 2,
                            dev_node: "nda0p2".into(),
                            label: None,
                            part_type: "ms-reserved".into(),
                            offset_bytes: 513 * mib,
                            size_bytes: 16 * mib,
                            detected_os: DetectedOs::WindowsMsr,
                            mounted_at: None,
                            active_swap: false,
                        },
                        PartitionInfo {
                            index: 3,
                            dev_node: "nda0p3".into(),
                            label: Some("Windows".into()),
                            part_type: "ms-basic-data".into(),
                            offset_bytes: 529 * mib,
                            size_bytes: 450 * gib,
                            detected_os: DetectedOs::Windows {
                                bitlocker: true,
                                fast_startup_dirty: false,
                            },
                            mounted_at: None,
                            active_swap: false,
                        },
                        PartitionInfo {
                            index: 4,
                            dev_node: "nda0p4".into(),
                            label: Some("WinRE".into()),
                            part_type: "ms-recovery".into(),
                            offset_bytes: 529 * mib + 450 * gib,
                            size_bytes: gib,
                            detected_os: DetectedOs::WindowsRecovery,
                            mounted_at: None,
                            active_swap: false,
                        },
                    ],
                    free_regions: vec![FreeRegion {
                        offset_bytes: 530 * mib + 451 * gib,
                        size_bytes: 570 * gib,
                    }],
                    blocked_reason: None,
                    is_removable: false,
                },
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "ada0".into(),
                        bus_path: "pci0:0:23:0".into(),
                        model: "Crucial MX500 512GB SATA".into(),
                        serial: "CT500MX500SSD1-991".into(),
                        wwn_or_eui64: None,
                        size_bytes: 512 * gib,
                        logical_sector_size: 512,
                        physical_sector_size: 4096,
                        generation: 1,
                    },
                    table_kind: PartitionTableKind::Empty,
                    partitions: Vec::new(),
                    free_regions: vec![FreeRegion {
                        offset_bytes: mib,
                        size_bytes: 511 * gib,
                    }],
                    blocked_reason: None,
                    is_removable: false,
                },
            ],
        };

        Self::from_fixtures(hw, disks, Duration::from_millis(350))
    }

    /// Legacy BIOS amd64 fixture for testing BIOS+GPT / BIOS+MBR UI paths and Tier N notice.
    pub fn demo_bios() -> Self {
        let gib = 1024_u64 * 1024 * 1024;
        let mib = 1024_u64 * 1024;
        let hw = HardwareReport {
            arch: "amd64".into(),
            firmware: FirmwareInfo {
                boot_method: FirmwareKind::Bios,
                secure_boot: false,
                setup_mode: false,
            },
            tpm: TpmInfo {
                present: false,
                tier: TpmTier::N,
                interface: "none".into(),
                manufacturer: String::new(),
                firmware_version: String::new(),
                known_bad: false,
                pcr_banks: Vec::new(),
            },
            display: DisplayInfo {
                bootfb_available: true,
                source: BootFbSource::VbeFb,
                width: 1024,
                height: 768,
                bpp: 32,
                stride: 1024 * 4,
                pixel_format: "BGRX8888".into(),
            },
            gpus: vec![GpuInfo {
                pci_loc: "pci0:0:2:0".into(),
                vendor_id: 0x8086,
                device_id: 0x3e9b,
                name: "Intel UHD Graphics (Safe Graphics)".into(),
                matched_driver: MatchedGpuDriver::BootFbOnly,
                trial_eligible: false,
                note: "Using Safe Graphics (atrium_bootfb + Tier-2 CPU)".into(),
            }],
            hid_devices: vec![HidDeviceInfo {
                dev_node: "atkbd0".into(),
                name: "AT Keyboard".into(),
                kind: HidKind::Keyboard,
            }],
            nics: Vec::new(),
            audio_devices: Vec::new(),
            cpu_model: "Intel Core i7-8750H".into(),
            cpu_cores: 6,
            ram_bytes: 16 * gib,
            battery: BatteryInfo {
                present: true,
                percent: Some(82),
                charging: true,
            },
        };

        let disks = DiskList {
            generation: 1,
            disks: vec![
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "da0".into(),
                        bus_path: "usb0:1:1".into(),
                        model: "Atrium Live USB".into(),
                        serial: "BIOS-LIVE-01".into(),
                        wwn_or_eui64: None,
                        size_bytes: 8 * gib,
                        logical_sector_size: 512,
                        physical_sector_size: 512,
                        generation: 1,
                    },
                    table_kind: PartitionTableKind::Mbr,
                    partitions: Vec::new(),
                    free_regions: Vec::new(),
                    blocked_reason: Some(BlockReason::LiveMedia),
                    is_removable: true,
                },
                DiskInfo {
                    identity: DiskIdentity {
                        dev_node: "ada0".into(),
                        bus_path: "ahcich0".into(),
                        model: "WD Blue 500GB SSD".into(),
                        serial: "WDS500G2B0A-42".into(),
                        wwn_or_eui64: None,
                        size_bytes: 500 * gib,
                        logical_sector_size: 512,
                        physical_sector_size: 4096,
                        generation: 1,
                    },
                    table_kind: PartitionTableKind::Empty,
                    partitions: Vec::new(),
                    free_regions: vec![FreeRegion {
                        offset_bytes: mib,
                        size_bytes: 499 * gib,
                    }],
                    blocked_reason: None,
                    is_removable: false,
                },
            ],
        };

        Self::from_fixtures(hw, disks, Duration::ZERO)
    }

    pub fn from_fixtures(hardware: HardwareReport, disks: DiskList, step_delay: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MockInner {
                hardware,
                disks,
                last_validation: None,
                armed: None,
                status: DaemonStatus {
                    state: InstallState::Idle,
                    current_stage: None,
                    percent: 0,
                    armed_plan_hash: None,
                    dry_run: true,
                    recent_logs: Vec::new(),
                },
                reboot_requested: None,
                fail_at_stage: None,
                step_delay,
                cancel_flag: Arc::new(AtomicBool::new(false)),
                token_seq: 1,
            })),
        }
    }

    /// Sets per-stage delay (use `Duration::ZERO` in headless unit tests).
    pub fn with_step_delay(self, delay: Duration) -> Self {
        if let Ok(mut g) = self.inner.lock() {
            g.step_delay = delay;
        }
        self
    }

    /// Injects a deterministic failure at `stage` to test failure recovery UI.
    pub fn with_failure_at(self, stage: InstallStage) -> Self {
        if let Ok(mut g) = self.inner.lock() {
            g.fail_at_stage = Some(stage);
        }
        self
    }

    /// Returns whether `Reboot` was invoked (and its `eject_hint`).
    pub fn reboot_requested(&self) -> Option<bool> {
        self.inner.lock().ok().and_then(|g| g.reboot_requested)
    }
}

impl InstallerBackend for MockBackend {
    fn probe_hardware(&self) -> Result<HardwareReport, String> {
        self.inner
            .lock()
            .map(|g| g.hardware.clone())
            .map_err(|_| "mock lock poisoned".into())
    }

    fn list_disks(&self) -> Result<DiskList, String> {
        self.inner
            .lock()
            .map(|g| g.disks.clone())
            .map_err(|_| "mock lock poisoned".into())
    }

    fn validate_plan(&self, plan: InstallPlan) -> Result<PlanValidation, String> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| "mock lock poisoned".to_string())?;
        let Some(disk) = g
            .disks
            .disks
            .iter()
            .find(|d| d.identity.dev_node == plan.target_disk.dev_node)
            .cloned()
        else {
            return Err(format!(
                "DiskBlocked: target disk '{}' not found",
                plan.target_disk.dev_node
            ));
        };
        let validation = validate_plan_invariants(&plan, &disk, &g.hardware.firmware);
        // Any ValidatePlan invalidates prior armed tokens per spec §3.2.
        g.armed = None;
        g.status.armed_plan_hash = None;
        g.last_validation = Some(validation.clone());
        Ok(validation)
    }

    fn arm_install(
        &self,
        plan_hash: [u8; 32],
        confirmation_phrase: String,
    ) -> Result<ArmGrant, String> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| "mock lock poisoned".to_string())?;
        let Some(val) = g.last_validation.as_ref() else {
            return Err("InvalidPlan: call ValidatePlan before ArmInstall".into());
        };
        if !val.valid {
            return Err("InvalidPlan: cannot arm an invalid installation plan".into());
        }
        if val.plan_hash != plan_hash {
            return Err("InvalidPlan: plan hash mismatch — re-validate plan".into());
        }
        if confirmation_phrase != val.required_confirmation {
            return Err(format!(
                "ConfirmationMismatch: expected exact phrase '{}'",
                val.required_confirmation
            ));
        }
        let seq = g.token_seq;
        g.token_seq = g.token_seq.saturating_add(1);
        let mut token = [0u8; 32];
        token[..8].copy_from_slice(&seq.to_le_bytes());
        token[8..16].copy_from_slice(&plan_hash[..8]);
        g.armed = Some(MockArmed {
            token,
            expires_at: Instant::now() + Duration::from_secs(ARM_TTL_SECS),
            used: false,
        });
        g.status.armed_plan_hash = Some(plan_hash);
        Ok(ArmGrant {
            arm_token: token,
            expires_in_secs: ARM_TTL_SECS,
        })
    }

    fn start_install(&self, arm_token: [u8; 32]) -> Result<InstallStream, String> {
        let (delay, fail_stage, cancel_flag, root_label, inner_arc) = {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| "mock lock poisoned".to_string())?;
            let Some(armed) = g.armed.as_mut() else {
                return Err("InvalidArmToken: no armed installation plan".into());
            };
            if armed.used {
                return Err("InvalidArmToken: arm token already consumed".into());
            }
            if Instant::now() > armed.expires_at {
                return Err("ArmTokenExpired: arm token expired".into());
            }
            if armed.token != arm_token {
                return Err("InvalidArmToken: arm token mismatch".into());
            }
            armed.used = true;
            g.cancel_flag.store(false, Ordering::SeqCst);
            g.status.state = InstallState::Running;
            g.status.percent = 0;
            g.status.recent_logs.clear();
            let root_label = g
                .last_validation
                .as_ref()
                .map(|v| v.root_gpt_label.clone())
                .unwrap_or_else(|| "atrium-demo0001".into());
            (
                g.step_delay,
                g.fail_at_stage,
                Arc::clone(&g.cancel_flag),
                root_label,
                Arc::clone(&self.inner),
            )
        };

        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("conditor-demo-install".into())
            .spawn(move || {
                let stages: [(InstallStage, u8, &str, &[&str]); 6] = [
                    (
                        InstallStage::PreflightVerify,
                        12,
                        "Verified physical disk identity and zero active mounts",
                        &[
                            "[stage 1/6] Re-verified GEOM DiskIdentity & generation",
                            "[stage 1/6] Confirmed zero active mounts, swap, or zpools on target",
                        ],
                    ),
                    (
                        InstallStage::PartitionAndFormat,
                        30,
                        "Applied 1 MiB-aligned partitions and formatted Tessera root",
                        &[
                            "[stage 2/6] Applied 1 MiB-aligned GPT partition table",
                            "[stage 2/6] mkfs-tessera (BLAKE3, 4 KiB sectors) complete",
                        ],
                    ),
                    (
                        InstallStage::UnpackAndConfigure,
                        62,
                        "Unpacked Atrium base system, kernel, kmods, and hardware.toml",
                        &[
                            "[stage 3/6] Unpacked Laminar kernel, fork kmods, and base userland",
                            "[stage 3/6] Wrote /etc/atrium/hardware.toml, /etc/fstab (zram-only), /etc/rc.conf (dumpdev=NO)",
                            "[stage 3/6] Set target / mode 0755; ran kldxref & opifex refresh-base",
                        ],
                    ),
                    (
                        InstallStage::SyncAndFsck,
                        78,
                        "Unmounted target and verified Tessera root with offline tessera-fsck",
                        &[
                            "[stage 4/6] sync && umount target root complete",
                            "[stage 4/6] tessera-fsck verified root superblock & BLAKE3 tree",
                        ],
                    ),
                    (
                        InstallStage::StageBootloader,
                        92,
                        "Atomically staged \\EFI\\atrium\\loader.efi onto ESP",
                        &[
                            "[stage 5/6] Staged \\EFI\\atrium\\loader.efi (write + fsync + atomic rename)",
                            "[stage 5/6] Existing Microsoft/third-party ESP files preserved untouched",
                        ],
                    ),
                    (
                        InstallStage::RegisterBootEntry,
                        100,
                        "Registered Atrium UEFI boot entry; ready to restart",
                        &[
                            "[stage 6/6] efibootmgr registered Atrium OS boot entry",
                            "[stage 6/6] Installation complete — first boot will launch atrium-oobe",
                        ],
                    ),
                ];

                for (stage, pct, msg, logs) in stages {
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    if cancel_flag.load(Ordering::SeqCst)
                        && matches!(stage, InstallStage::PreflightVerify)
                    {
                        let prog = InstallProgress {
                            stage,
                            stage_index: stage.index(),
                            total_stages: 6,
                            percent: pct,
                            state: InstallState::Cancelled,
                            message: "Installation cancelled safely before disk writes".into(),
                            log_lines: vec!["[cancel] Aborted cleanly in pre-flight".into()],
                            error: Some("Cancelled by user".into()),
                            recovery_key: None,
                        };
                        if let Ok(mut g) = inner_arc.lock() {
                            g.status.state = InstallState::Cancelled;
                        }
                        let _ = tx.send(Ok(prog));
                        return;
                    }
                    if fail_stage == Some(stage) {
                        let err_msg = format!(
                            "Simulated failure during {} (ESP & NVRAM untouched)",
                            stage.title()
                        );
                        let prog = InstallProgress {
                            stage,
                            stage_index: stage.index(),
                            total_stages: 6,
                            percent: pct,
                            state: InstallState::Failed(err_msg.clone()),
                            message: err_msg.clone(),
                            log_lines: vec![
                                format!("[ERROR] {err_msg}"),
                                format!("[diag] root_gpt_label={root_label} (rollback clean)"),
                            ],
                            error: Some(err_msg.clone()),
                            recovery_key: None,
                        };
                        if let Ok(mut g) = inner_arc.lock() {
                            g.status.state = InstallState::Failed(err_msg);
                            g.status.current_stage = Some(stage);
                            g.status.recent_logs.extend(prog.log_lines.clone());
                        }
                        let _ = tx.send(Ok(prog));
                        return;
                    }
                    let is_done = stage == InstallStage::RegisterBootEntry;
                    let mut lines: Vec<String> = logs.iter().map(|s| (*s).to_string()).collect();
                    if stage == InstallStage::PartitionAndFormat {
                        lines.push(format!("[stage 2/6] GPT root label: {root_label}"));
                    }
                    let state = if is_done {
                        InstallState::Completed
                    } else {
                        InstallState::Running
                    };
                    let prog = InstallProgress {
                        stage,
                        stage_index: stage.index(),
                        total_stages: 6,
                        percent: pct,
                        state: state.clone(),
                        message: msg.to_string(),
                        log_lines: lines.clone(),
                        error: None,
                        recovery_key: None,
                    };
                    if let Ok(mut g) = inner_arc.lock() {
                        g.status.state = state;
                        g.status.current_stage = Some(stage);
                        g.status.percent = pct;
                        g.status.recent_logs.extend(lines);
                    }
                    if tx.send(Ok(prog)).is_err() || is_done {
                        return;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn demo install thread: {e}"))?;

        Ok(InstallStream::from_receiver(rx))
    }

    fn cancel_install(&self) -> Result<CancelResult, String> {
        let g = self
            .inner
            .lock()
            .map_err(|_| "mock lock poisoned".to_string())?;
        if g.status.state != InstallState::Running {
            return Ok(CancelResult::NotRunning);
        }
        g.cancel_flag.store(true, Ordering::SeqCst);
        match g.status.current_stage {
            None | Some(InstallStage::PreflightVerify) => Ok(CancelResult::Cancelled),
            Some(InstallStage::PartitionAndFormat | InstallStage::StageBootloader) => {
                Ok(CancelResult::CannotCancelInStage)
            }
            Some(_) => Ok(CancelResult::Deferred),
        }
    }

    fn get_status(&self) -> Result<DaemonStatus, String> {
        self.inner
            .lock()
            .map(|g| g.status.clone())
            .map_err(|_| "mock lock poisoned".into())
    }

    fn reboot(&self, eject_hint: bool) -> Result<(), String> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| "mock lock poisoned".to_string())?;
        if g.status.state == InstallState::Running {
            return Err("InstallInProgress: cannot reboot while installation is running".into());
        }
        g.reboot_requested = Some(eject_hint);
        Ok(())
    }

    fn is_demo(&self) -> bool {
        true
    }
}
