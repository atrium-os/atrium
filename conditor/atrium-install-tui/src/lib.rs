//! `atrium-install-tui` library: typed Aqueduct `CLASS_INSTALLER = 22` client,
//! unattended JSON installer runner, and human-readable console formatters.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

use aqueduct::Connection;
use conditor_proto::{
    default_enable_ab_roots_for_disk, recv_event_or_response, recv_response, send_request,
    ArmGrant, BootLayout, CancelResult, DaemonStatus, DiskList, Event, FdeMode, FdePlan,
    HardwareReport, IncomingFrame, InstallPlan, InstallProgress, InstallState, PartitionStrategy,
    PlanValidation, Request, Response, TpmTier, UserAccountConfig, WorkPersonaConfig,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Default request timeout for non-streaming RPCs.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard byte cap on a single interactive serial prompt line (`4 KiB`).
pub const MAX_PROMPT_LINE_BYTES: usize = 4096;

/// Typed client for `conditord`'s `CLASS_INSTALLER = 22` Unix socket.
pub struct InstallerClient {
    conn: Connection,
}

impl InstallerClient {
    pub fn connect(socket: &Path) -> io::Result<Self> {
        let mut conn = Connection::connect(socket)?;
        conn.set_cache_cap(0);
        conn.set_read_timeout(Some(RPC_TIMEOUT))?;
        Ok(Self { conn })
    }

    fn call(&mut self, req: &Request) -> Result<Response, String> {
        self.conn
            .set_read_timeout(Some(RPC_TIMEOUT))
            .map_err(|e| format!("set timeout failed: {e}"))?;
        send_request(&mut self.conn, req).map_err(|e| format!("send request failed: {e}"))?;
        let resp = recv_response(&mut self.conn).map_err(|e| e.to_string())?;
        if let Response::Error(err) = resp {
            return Err(err.to_string());
        }
        Ok(resp)
    }

    pub fn probe_hardware(&mut self) -> Result<HardwareReport, String> {
        match self.call(&Request::ProbeHardware)? {
            Response::Hardware(hw) => Ok(hw),
            other => Err(format!("unexpected response to ProbeHardware: {other:?}")),
        }
    }

    pub fn list_disks(&mut self) -> Result<DiskList, String> {
        match self.call(&Request::ListDisks)? {
            Response::Disks(list) => Ok(list),
            other => Err(format!("unexpected response to ListDisks: {other:?}")),
        }
    }

    pub fn validate_plan(&mut self, plan: InstallPlan) -> Result<PlanValidation, String> {
        match self.call(&Request::ValidatePlan(plan))? {
            Response::Plan(pv) => Ok(pv),
            other => Err(format!("unexpected response to ValidatePlan: {other:?}")),
        }
    }

    pub fn arm_install(
        &mut self,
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

    pub fn execute_install<F>(
        &mut self,
        arm_token: [u8; 32],
        mut on_progress: F,
    ) -> Result<InstallProgress, String>
    where
        F: FnMut(&InstallProgress),
    {
        match self.call(&Request::ExecuteInstall { arm_token })? {
            Response::InstallStarted => {}
            other => return Err(format!("unexpected response to ExecuteInstall: {other:?}")),
        }

        // Stream events with bounded per-event timeout (10 min for large payload unpacks).
        self.conn
            .set_read_timeout(Some(Duration::from_secs(600)))
            .map_err(|e| format!("set stream timeout failed: {e}"))?;

        loop {
            match recv_event_or_response(&mut self.conn).map_err(|e| e.to_string())? {
                IncomingFrame::Event(Event::Progress(p)) => {
                    on_progress(&p);
                    match &p.state {
                        InstallState::Completed => return Ok(p),
                        InstallState::Failed(msg) => return Err(msg.clone()),
                        InstallState::Cancelled => return Err("installation cancelled".into()),
                        InstallState::Idle | InstallState::Running => {}
                    }
                }
                IncomingFrame::Response(Response::Error(err)) => return Err(err.to_string()),
                IncomingFrame::Response(other) => {
                    return Err(format!("unexpected response during stream: {other:?}"));
                }
            }
        }
    }

    pub fn cancel_install(&mut self) -> Result<CancelResult, String> {
        match self.call(&Request::CancelInstall)? {
            Response::Cancel(c) => Ok(c),
            other => Err(format!("unexpected response to CancelInstall: {other:?}")),
        }
    }

    pub fn get_status(&mut self) -> Result<DaemonStatus, String> {
        match self.call(&Request::GetStatus)? {
            Response::Status(st) => Ok(st),
            other => Err(format!("unexpected response to GetStatus: {other:?}")),
        }
    }

    pub fn reboot(&mut self, eject_hint: bool) -> Result<(), String> {
        match self.call(&Request::Reboot { eject_hint })? {
            Response::Ack => Ok(()),
            other => Err(format!("unexpected response to Reboot: {other:?}")),
        }
    }
}

/// Unattended JSON installation specification for automated CI / headless installs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnattendedPlanFile {
    pub target_disk: String,
    #[serde(default = "default_strategy")]
    pub strategy: UnattendedStrategy,
    pub username: String,
    #[serde(default)]
    pub full_name: String,
    pub hostname: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_keymap")]
    pub keymap: String,
    #[serde(default = "default_true")]
    pub use_24h_clock: bool,
    #[serde(default)]
    pub work_persona: Option<WorkPersonaConfig>,
    #[serde(default)]
    pub enable_scratch_workspace: bool,
    #[serde(default = "default_true")]
    pub enable_gpu_trial: bool,
    #[serde(default)]
    pub zram_geli_backing_bytes: Option<u64>,
    #[serde(default)]
    pub payload_source: Option<String>,
    /// Explicit confirmation phrase (e.g. `"ERASE nda0"`). Required for safety!
    pub confirmation_phrase: String,
    #[serde(default)]
    pub auto_reboot: bool,
    /// Optional explicit A/B root override; defaults to `true` on UEFI GuidedErase disks >= MIN_AB_ROOTS_DISK_BYTES.
    #[serde(default)]
    pub enable_ab_roots: Option<bool>,
    /// Optional native Tessera Full Disk Encryption plan.
    #[serde(default)]
    pub fde: Option<FdePlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum UnattendedStrategy {
    GuidedUefi,
    GuidedBiosGpt {
        #[serde(default)]
        set_active_pmbr: bool,
    },
    GuidedBiosMbr,
    DualBoot {
        existing_esp_dev: String,
        offset_bytes: u64,
        size_bytes: u64,
        #[serde(default = "default_true")]
        preserve_boot_order: bool,
        #[serde(default)]
        boot_next_once: bool,
    },
}

fn default_strategy() -> UnattendedStrategy {
    UnattendedStrategy::GuidedUefi
}
fn default_timezone() -> String {
    "UTC".into()
}
fn default_keymap() -> String {
    "us".into()
}
fn default_true() -> bool {
    true
}

impl UnattendedStrategy {
    fn into_proto(self) -> PartitionStrategy {
        match self {
            UnattendedStrategy::GuidedUefi => PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
            UnattendedStrategy::GuidedBiosGpt { set_active_pmbr } => {
                PartitionStrategy::GuidedErase {
                    boot_layout: BootLayout::BiosGpt { set_active_pmbr },
                }
            }
            UnattendedStrategy::GuidedBiosMbr => PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::BiosMbr,
            },
            UnattendedStrategy::DualBoot {
                existing_esp_dev,
                offset_bytes,
                size_bytes,
                preserve_boot_order,
                boot_next_once,
            } => PartitionStrategy::DualBootAlongside {
                existing_esp_dev,
                offset_bytes,
                size_bytes,
                preserve_boot_order,
                boot_next_once,
            },
        }
    }
}

/// Execute an unattended install from a parsed [`UnattendedPlanFile`].
pub fn run_unattended<W: Write>(
    client: &mut InstallerClient,
    spec: UnattendedPlanFile,
    out: &mut W,
) -> Result<InstallProgress, String> {
    let disks = client.list_disks()?;
    let target = disks
        .disks
        .iter()
        .find(|d| d.identity.dev_node == spec.target_disk)
        .ok_or_else(|| format!("target disk '{}' not found", spec.target_disk))?;

    if let Some(reason) = &target.blocked_reason {
        return Err(format!(
            "target disk '{}' is blocked ({reason:?})",
            spec.target_disk
        ));
    }

    let full_name = if spec.full_name.is_empty() {
        spec.username.clone()
    } else {
        spec.full_name.clone()
    };

    let strategy = spec.strategy.into_proto();
    let enable_ab_roots = spec.enable_ab_roots.unwrap_or_else(|| match &strategy {
        PartitionStrategy::GuidedErase { boot_layout } => default_enable_ab_roots_for_disk(
            *boot_layout,
            target.identity.size_bytes,
            spec.zram_geli_backing_bytes,
        ),
        _ => false,
    });

    let mut plan = InstallPlan {
        target_disk: target.identity.clone(),
        strategy,
        account: UserAccountConfig {
            username: spec.username,
            full_name,
            hostname: spec.hostname,
            timezone: spec.timezone,
            keymap: spec.keymap,
            use_24h_clock: spec.use_24h_clock,
            work_persona: spec.work_persona,
            enable_scratch_workspace: spec.enable_scratch_workspace,
        },
        enable_gpu_trial: spec.enable_gpu_trial,
        zram_geli_backing_bytes: spec.zram_geli_backing_bytes,
        payload_source: spec.payload_source,
        enable_ab_roots,
        fde: spec.fde,
    };

    let validation = client.validate_plan(plan.clone())?;
    // Scrub local passphrase/PIN copy once validation checked; re-send inside ArmInstall/ValidatePlan isn't needed.
    plan.fde = None;
    for w in &validation.warnings {
        let _ = writeln!(out, "[WARN {}] {}", w.code, w.message);
    }
    if !validation.valid {
        return Err(format!(
            "plan validation failed: {}",
            validation.errors.join("; ")
        ));
    }

    let _ = writeln!(
        out,
        "Plan validated (root label: {}, confirmation: '{}')",
        validation.root_gpt_label, validation.required_confirmation
    );

    let grant = client.arm_install(validation.plan_hash, spec.confirmation_phrase)?;
    let _ = writeln!(
        out,
        "Install armed (expires in {}s); starting 6-stage write pipeline...",
        grant.expires_in_secs
    );

    let final_progress = client.execute_install(grant.arm_token, |p| {
        let _ = writeln!(
            out,
            "[{}/{} {:>3}%] {}: {}",
            p.stage_index,
            p.total_stages,
            p.percent,
            p.stage.title(),
            p.message
        );
        for line in &p.log_lines {
            let _ = writeln!(out, "    {line}");
        }
    })?;

    if let Some(code) = &final_progress.recovery_key {
        let _ = writeln!(
            out,
            "\nIMPORTANT — Tessera FDE Recovery Key (shown once, save offline):\n  {code}\n"
        );
    }

    if spec.auto_reboot {
        let _ = writeln!(out, "Requesting reboot...");
        client.reboot(true)?;
    }

    Ok(final_progress)
}

/// Format a human-readable hardware report summary.
pub fn format_hardware_report(hw: &HardwareReport) -> String {
    let mut s = String::new();
    s.push_str("=== Atrium Hardware Probe ===\n");
    s.push_str(&format!(
        "Arch:      {}\nCPU:       {} ({} cores)\nRAM:       {} MiB\n",
        hw.arch,
        hw.cpu_model,
        hw.cpu_cores,
        hw.ram_bytes / (1024 * 1024)
    ));
    s.push_str(&format!(
        "Firmware:  {:?} (SecureBoot={}, SetupMode={})\n",
        hw.firmware.boot_method, hw.firmware.secure_boot, hw.firmware.setup_mode
    ));
    s.push_str(&format!(
        "TPM 2.0:   present={} tier={:?} interface={}\n",
        hw.tpm.present, hw.tpm.tier, hw.tpm.interface
    ));
    s.push_str(&format!(
        "Display:   bootfb={} {:?} {}x{} {}bpp ({})\n",
        hw.display.bootfb_available,
        hw.display.source,
        hw.display.width,
        hw.display.height,
        hw.display.bpp,
        hw.display.pixel_format
    ));
    for g in &hw.gpus {
        s.push_str(&format!(
            "GPU:       {} [{}] driver={:?} trial_eligible={}\n",
            g.name, g.pci_loc, g.matched_driver, g.trial_eligible
        ));
    }
    s.push_str(&format!(
        "HID:       {} device(s) | NICs: {} | Audio: {} | Battery: {}\n",
        hw.hid_devices.len(),
        hw.nics.len(),
        hw.audio_devices.len(),
        hw.battery.present
    ));
    s
}

/// Format a human-readable disk inventory table.
pub fn format_disk_list(list: &DiskList) -> String {
    let mut s = format!("=== Detected Disks (generation {}) ===\n", list.generation);
    for d in &list.disks {
        let gib = d.identity.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let status = match &d.blocked_reason {
            Some(r) => format!("BLOCKED ({r:?})"),
            None => "AVAILABLE".into(),
        };
        s.push_str(&format!(
            "- {:<6} {:>6.1} GiB  {} (serial: {}, {}B/{}B) [{:?}] -> {}\n",
            d.identity.dev_node,
            gib,
            d.identity.model,
            d.identity.serial,
            d.identity.logical_sector_size,
            d.identity.physical_sector_size,
            d.table_kind,
            status
        ));
        for p in &d.partitions {
            s.push_str(&format!(
                "    {:<8} {:>6} MiB  type={} os={:?}\n",
                p.dev_node,
                p.size_bytes / (1024 * 1024),
                p.part_type,
                p.detected_os
            ));
        }
    }
    s
}

/// Read a bounded secret (passphrase or PIN) from an inherited file descriptor (`>= 3`).
pub fn read_secret_from_fd(fd: i32, max_bytes: usize) -> Result<Zeroizing<String>, String> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    let take_limit = checked_secret_fd_limit(fd, max_bytes)
        .ok_or_else(|| format!("refusing secret fd {fd} with max_bytes={max_bytes}"))?;
    // SAFETY: Caller passes an open inherited fd >= 3; wrapping in `File` owns closing it once.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut raw = Zeroizing::new(Vec::new());
    let mut limited = (&mut file).take(take_limit);
    limited
        .read_to_end(&mut raw)
        .map_err(|e| format!("read secret fd {fd}: {e}"))?;
    while matches!(raw.last(), Some(b'\n' | b'\r')) {
        raw.pop();
    }
    if raw.len() > max_bytes {
        return Err(format!("secret on fd {fd} exceeds {max_bytes} bytes"));
    }
    let s = String::from_utf8(std::mem::take(&mut *raw))
        .map_err(|_| format!("secret on fd {fd} is not valid UTF-8"))?;
    Ok(Zeroizing::new(s))
}

/// Interactive serial/console installer session over arbitrary `BufRead`/`Write`.
pub fn run_interactive<R: BufRead, W: Write>(
    client: &mut InstallerClient,
    input: &mut R,
    out: &mut W,
) -> Result<(), String> {
    run_interactive_with_fde(client, input, out, None)
}

/// Interactive session with an optional pre-populated [`FdePlan`] from `--fde*` CLI flags.
pub fn run_interactive_with_fde<R: BufRead, W: Write>(
    client: &mut InstallerClient,
    input: &mut R,
    out: &mut W,
    cli_fde: Option<FdePlan>,
) -> Result<(), String> {
    let hw = client.probe_hardware()?;
    writeln!(out, "{}", format_hardware_report(&hw)).map_err(|e| e.to_string())?;

    let disks = client.list_disks()?;
    writeln!(out, "{}", format_disk_list(&disks)).map_err(|e| e.to_string())?;

    let available: Vec<_> = disks
        .disks
        .iter()
        .filter(|d| d.blocked_reason.is_none())
        .collect();
    if available.is_empty() {
        return Err("no eligible installation disks found".into());
    }

    let disk_dev = prompt_line(
        input,
        out,
        &format!(
            "Target disk device [{}]: ",
            available[0].identity.dev_node
        ),
        &available[0].identity.dev_node,
    )?;
    let target = available
        .iter()
        .find(|d| d.identity.dev_node == disk_dev)
        .ok_or_else(|| format!("disk '{disk_dev}' is not available or is blocked"))?;

    let default_layout = match hw.firmware.boot_method {
        conditor_proto::FirmwareKind::Uefi => "uefi",
        conditor_proto::FirmwareKind::Bios => "bios-gpt",
    };
    let layout_choice = prompt_line(
        input,
        out,
        &format!("Layout (uefi / bios-gpt / bios-mbr) [{default_layout}]: "),
        default_layout,
    )?;
    let boot_layout = match layout_choice.as_str() {
        "uefi" => BootLayout::UefiGpt,
        "bios-gpt" => BootLayout::BiosGpt {
            set_active_pmbr: false,
        },
        "bios-mbr" => BootLayout::BiosMbr,
        other => return Err(format!("unknown boot layout '{other}'")),
    };

    let username = prompt_line(input, out, "Username [atrium]: ", "atrium")?;
    let full_name = prompt_line(input, out, "Full name [Atrium User]: ", "Atrium User")?;
    let hostname = prompt_line(input, out, "Hostname [atrium]: ", "atrium")?;
    let timezone = prompt_line(input, out, "Timezone [UTC]: ", "UTC")?;
    let keymap = prompt_line(input, out, "Keymap [us]: ", "us")?;

    let fde = if let Some(preset) = cli_fde {
        Some(preset)
    } else {
        let tpm_capable = matches!(hw.tpm.tier, TpmTier::T | TpmTier::M);
        let fde_prompt = if tpm_capable {
            "Full Disk Encryption (none / tpm / tpm-pin / passphrase) [none]: "
        } else {
            "Full Disk Encryption (none / passphrase) [none]: "
        };
        let choice = prompt_line(input, out, fde_prompt, "none")?;
        let mode = match choice.as_str() {
            "none" => FdeMode::None,
            "tpm" if tpm_capable => FdeMode::TpmUnattended,
            "tpm-pin" if tpm_capable => FdeMode::TpmPin,
            "passphrase" => FdeMode::Passphrase,
            "tpm" | "tpm-pin" => {
                return Err(format!("FDE mode '{choice}' requires TPM 2.0 (Tier T/M)"));
            }
            other => return Err(format!("unknown FDE mode '{other}'")),
        };
        match mode {
            FdeMode::None => None,
            FdeMode::TpmUnattended => Some(FdePlan {
                mode,
                enc_suite: 1,
                passphrase: None,
                pin: None,
                require_root_fde: true,
                enable_data_fde: true,
            }),
            FdeMode::TpmPin => {
                let pin1 = prompt_secret_line(input, out, "TPM Boot PIN (4-64 chars): ")?;
                let pin2 = prompt_secret_line(input, out, "Confirm TPM Boot PIN: ")?;
                if pin1.as_str() != pin2.as_str() {
                    return Err("TPM Boot PIN entries did not match".into());
                }
                if !fde_secret_len_ok(true, pin1.len()) {
                    return Err("TPM Boot PIN must be 4..=64 bytes".into());
                }
                Some(FdePlan {
                    mode,
                    enc_suite: 1,
                    passphrase: None,
                    pin: Some(pin1.to_string()),
                    require_root_fde: true,
                    enable_data_fde: true,
                })
            }
            FdeMode::Passphrase => {
                let p1 = prompt_secret_line(input, out, "Disk passphrase (8-256 chars): ")?;
                let p2 = prompt_secret_line(input, out, "Confirm disk passphrase: ")?;
                if p1.as_str() != p2.as_str() {
                    return Err("Disk passphrase entries did not match".into());
                }
                if !fde_secret_len_ok(false, p1.len()) {
                    return Err("Disk passphrase must be 8..=256 bytes".into());
                }
                Some(FdePlan {
                    mode,
                    enc_suite: 1,
                    passphrase: Some(p1.to_string()),
                    pin: None,
                    require_root_fde: true,
                    enable_data_fde: true,
                })
            }
        }
    };

    let mut plan = InstallPlan {
        target_disk: target.identity.clone(),
        strategy: PartitionStrategy::GuidedErase { boot_layout },
        account: UserAccountConfig {
            username,
            full_name,
            hostname,
            timezone,
            keymap,
            use_24h_clock: true,
            work_persona: None,
            enable_scratch_workspace: false,
        },
        enable_gpu_trial: true,
        zram_geli_backing_bytes: None,
        payload_source: None,
        enable_ab_roots: default_enable_ab_roots_for_disk(
            boot_layout,
            target.identity.size_bytes,
            None,
        ),
        fde,
    };

    let validation = client.validate_plan(plan.clone())?;
    plan.fde = None;
    for w in &validation.warnings {
        writeln!(out, "WARNING [{}]: {}", w.code, w.message).map_err(|e| e.to_string())?;
    }
    if !validation.valid {
        return Err(format!(
            "plan validation failed: {}",
            validation.errors.join("; ")
        ));
    }

    writeln!(
        out,
        "\nDestructive targets: {}\nTo proceed, type exact confirmation phrase: {}",
        validation.destructive_targets.join(", "),
        validation.required_confirmation
    )
    .map_err(|e| e.to_string())?;

    let typed = prompt_line(input, out, "Confirmation: ", "")?;
    let grant = client.arm_install(validation.plan_hash, typed)?;
    let final_progress = client.execute_install(grant.arm_token, |p| {
        let _ = writeln!(
            out,
            "[{}/{} {:>3}%] {}: {}",
            p.stage_index,
            p.total_stages,
            p.percent,
            p.stage.title(),
            p.message
        );
    })?;

    if let Some(code) = &final_progress.recovery_key {
        writeln!(
            out,
            "\n=== Tessera FDE Recovery Key (write this down; shown once) ===\n  {code}\n"
        )
        .map_err(|e| e.to_string())?;
        let _ = prompt_line(
            input,
            out,
            "Press Enter after saving your recovery key: ",
            "",
        )?;
    }

    writeln!(
        out,
        "\nInstallation complete! Remove install media before rebooting."
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn read_bounded_line<R: BufRead>(input: &mut R) -> Result<String, String> {
    let mut raw = Vec::new();
    let mut total = 0usize;
    loop {
        let chunk = input.fill_buf().map_err(|e| e.to_string())?;
        if chunk.is_empty() {
            break;
        }
        let nl = chunk.iter().position(|&b| b == b'\n');
        let take = nl.map_or(chunk.len(), |i| i + 1);
        total = total.saturating_add(take);
        if total > MAX_PROMPT_LINE_BYTES {
            return Err(format!("input line exceeds {MAX_PROMPT_LINE_BYTES} bytes"));
        }
        raw.extend_from_slice(&chunk[..take]);
        input.consume(take);
        if nl.is_some() {
            break;
        }
    }
    String::from_utf8(raw).map_err(|_| "input line is not valid UTF-8".to_string())
}

fn prompt_line<R: BufRead, W: Write>(
    input: &mut R,
    out: &mut W,
    prompt: &str,
    default: &str,
) -> Result<String, String> {
    write!(out, "{prompt}").map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    let line = read_bounded_line(input)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn prompt_secret_line<R: BufRead, W: Write>(
    input: &mut R,
    out: &mut W,
    prompt: &str,
) -> Result<Zeroizing<String>, String> {
    use zeroize::Zeroize;
    write!(out, "{prompt}").map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    let mut line = read_bounded_line(input)?;
    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
    line.zeroize();
    Ok(Zeroizing::new(trimmed))
}

#[inline]
pub(crate) fn checked_secret_fd_limit(fd: i32, max_bytes: usize) -> Option<u64> {
    if fd < 3 || max_bytes == 0 || max_bytes > 4096 {
        return None;
    }
    Some((max_bytes as u64).saturating_add(2))
}

#[inline]
pub(crate) fn fde_secret_len_ok(is_pin: bool, len: usize) -> bool {
    if is_pin {
        (4..=64).contains(&len)
    } else {
        (8..=256).contains(&len)
    }
}

#[inline]
pub(crate) fn checked_line_total(cur: usize, chunk_len: usize) -> Option<usize> {
    let total = cur.checked_add(chunk_len)?;
    (total <= MAX_PROMPT_LINE_BYTES).then_some(total)
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn bounded_prompt_and_secret_helpers_reject_oversize_and_invalid_fds() {
        let ok = b"atrium\n";
        assert_eq!(read_bounded_line(&mut &ok[..]).unwrap(), "atrium\n");

        let huge = vec![b'x'; MAX_PROMPT_LINE_BYTES + 1];
        assert!(read_bounded_line(&mut &huge[..]).is_err());

        assert_eq!(checked_secret_fd_limit(2, 64), None);
        assert_eq!(checked_secret_fd_limit(3, 0), None);
        assert_eq!(checked_secret_fd_limit(3, 5000), None);
        assert_eq!(checked_secret_fd_limit(3, 64), Some(66));

        assert!(!fde_secret_len_ok(true, 3));
        assert!(fde_secret_len_ok(true, 4));
        assert!(!fde_secret_len_ok(false, 7));
        assert!(fde_secret_len_ok(false, 8));
        assert_eq!(checked_line_total(MAX_PROMPT_LINE_BYTES, 1), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_checked_secret_fd_limit_bounds() {
        let fd: i32 = kani::any();
        let max_bytes: usize = kani::any();
        if let Some(limit) = checked_secret_fd_limit(fd, max_bytes) {
            assert!(fd >= 3);
            assert!(max_bytes > 0 && max_bytes <= 4096);
            assert_eq!(limit, (max_bytes as u64) + 2);
        }
    }

    #[kani::proof]
    fn verify_fde_secret_len_bounds() {
        let is_pin: bool = kani::any();
        let len: usize = kani::any();
        if fde_secret_len_ok(is_pin, len) {
            if is_pin {
                assert!(len >= 4 && len <= 64);
            } else {
                assert!(len >= 8 && len <= 256);
            }
        }
    }

    #[kani::proof]
    fn verify_checked_line_total_no_overflow() {
        let cur: usize = kani::any();
        let chunk: usize = kani::any();
        if let Some(total) = checked_line_total(cur, chunk) {
            assert!(total >= cur && total <= MAX_PROMPT_LINE_BYTES);
        }
    }
}
