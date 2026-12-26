//! Per-capability translators (spec §5).
//!
//! Each `apply_<cap>` is a small pure function that mutates the
//! `JailConfig` to grant that capability. Composable: `apply_all`
//! walks the manifest's `Capabilities` and dispatches.
//!
//! New capabilities are added by:
//!   1. Extending `Capabilities` in portcullis-toml/src/schema.rs.
//!   2. Adding an `apply_<cap>` function here.
//!   3. Calling it from `apply_all`.
//!   4. Adding a unit test.

use std::path::PathBuf;

use portcullis_toml::{Capabilities, NetworkCap};

use crate::{BuildError, BuildOpts, JailConfig, Value};

pub fn apply_all(
    caps: &Capabilities,
    jc: &mut JailConfig,
    opts: &BuildOpts,
) -> Result<(), BuildError> {
    if let Some(g) = &caps.graphics {
        apply_graphics(g, jc, opts)?;
    }
    if caps.gpu.is_some_and(|gpu| gpu.access) {
        apply_client_socket("fresco-gpu", jc, opts);
    }
    if caps.clipboard == Some(true) {
        apply_socket("clipboard.sock", jc, opts);
    }
    if caps.notify == Some(true) {
        apply_socket("notify.sock", jc, opts);
    }
    if caps.open_uri == Some(true) {
        // Monstrator, the link opener (opening-links.md §6).
        apply_socket("monstrator", jc, opts);
    }
    if caps.audio == Some(true) {
        apply_audio(jc, opts);
    }
    if caps.microphone == Some(true) {
        apply_microphone(jc, opts);
    }
    if caps.audio_monitor == Some(true) {
        apply_audio_monitor(jc, opts);
    }
    if caps.audio_control == Some(true) {
        apply_audio_control(jc, opts);
    }
    if caps.status_item == Some(true) {
        apply_socket("forum-status.sock", jc, opts);
    }
    if caps.screen_capture == Some(true) {
        // forum-wm's capture socket (screenshot.md §3.2): reaching it is the
        // capability; forum-wm names the app from the launch registry. Read
        // only: the app connects, and can't touch forum-wm's socket file.
        apply_client_socket("forum-capture", jc, opts);
    }
    // The lock screen shows ringing alarms (`alarm-surface`): the same
    // socket, where praecod knows it by the registry, not by the mount.
    if caps.alarms == Some(true) || caps.alarm_surface == Some(true) {
        // praecod's alarm socket (clock.md §5): reaching it is the
        // capability; Praeco names the app from the launch registry and
        // bounds each alarm by its shape. Read only, as forum-capture.
        apply_client_socket("praeco-alarm", jc, opts);
    }
    if caps.printers_configure == Some(true) {
        // prelumd (printing.md §6.4), which knows the settings app by the
        // launch registry and gives it the printers ops, never printing.
        apply_socket("print.sock", jc, opts);
    }
    if caps.backups == Some(true) {
        // horreumd (backup.md §14), which knows Settings and Files by the
        // launch registry and has the person confirm every delete and
        // restore on Sigillum's sheet. Read only: horreumd owns the dir.
        apply_client_socket("horreum", jc, opts);
    }
    if caps.media_control == Some(true) {
        apply_media_control(jc, opts);
    }
    if caps.removable_media == Some(true) || caps.removable_files == Some(true) || caps.file_picker == Some(true) || caps.backups == Some(true) {
        // dispensatord's media socket (device-assignment.md §6.6).
        apply_socket("removable-media.sock", jc, opts);
    }
    if caps.app_grants == Some(true) {
        apply_socket("opifex", jc, opts);
    }
    if caps.app_grants == Some(true) || caps.removable_files == Some(true) || caps.workspace_exec == Some(true) {
        // The install sheet's: the file manager hands it a double-clicked
        // `.insula` as a descriptor, an IDE the bundle it just made
        // (opifex.md §7.4, dev-tools.md §3.9). Asking only shows the person
        // the sheet; it installs nothing by itself, and only what a
        // publisher key on the side-load list signed.
        apply_socket("opifex-sheet", jc, opts);
    }
    if caps.arca_courier == Some(true) && caps.navigator_broker != Some(true) {
        apply_socket("arca-courier", jc, opts);
    }
    if caps.arca == Some(true) {
        // arcad (arca.md §9, app-composition.md §3 C8): the app API, which
        // arcad scopes by the peer's launch-registry identity to the app's
        // own items; there is no call for another app's.
        apply_socket("arca", jc, opts);
    }
    if caps.session_lock == Some(true) {
        // ostiarius's lock-only socket (docs/spec/lock-screen.md §2).
        apply_socket("ostiarius-lock.sock", jc, opts);
    }
    if caps.device_list == Some(true) {
        // dispensatord's device list (device-assignment.md §6.10).
        apply_socket("device-list.sock", jc, opts);
    }
    if caps.bluetooth_control == Some(true) {
        // vinculumd's control socket (bluetooth.md §13).
        apply_socket("bluetooth-control.sock", jc, opts);
    }
    if caps.display_settings == Some(true) {
        // forum-wm's settings socket (curia.md §11): displays, text size,
        // light/dark, and nothing else of forum-ctl.
        apply_socket("display-settings.sock", jc, opts);
    }
    // atrium-netconf's sockets (atrium-net.md §7.1): one per capability, so
    // the socket an app reaches is what it may do.
    if caps.network_read == Some(true) {
        apply_socket("network-read.sock", jc, opts);
    }
    if caps.network_details == Some(true) {
        apply_socket("network-details.sock", jc, opts);
    }
    if caps.network_wifi == Some(true) {
        apply_socket("network-wifi.sock", jc, opts);
    }
    if caps.wifi_nearby == Some(true) {
        apply_socket("wifi-nearby.sock", jc, opts);
    }
    if caps.network_configure == Some(true) {
        apply_socket("network-configure.sock", jc, opts);
    }
    // atrium-crypta-ctl's sockets (vpn.md §7.2), likewise one per capability.
    if caps.vpn_read == Some(true) {
        apply_socket("vpn-read.sock", jc, opts);
    }
    if caps.vpn_use == Some(true) {
        apply_socket("vpn-use.sock", jc, opts);
    }
    if caps.vpn_configure == Some(true) {
        apply_socket("vpn-configure.sock", jc, opts);
    }
    if caps.navigator_page == Some(true) {
        // navigatord's ticket socket (navigator-ui.md §2.1), nothing else of it.
        apply_socket("navigator-page.sock", jc, opts);
    }
    if caps.navigator_broker == Some(true) {
        apply_navigator_broker(jc, opts);
    }
    if caps.notification_shelf == Some(true) {
        // Forum's shelf grants a press on a toast's action (tabula.md §5.5);
        // frescod lets only Forum's uid grant.
        apply_socket("fresco-activation.sock", jc, opts);
        // And draws the alarm cards and answers them (clock.md §5).
        apply_client_socket("praeco-alarm", jc, opts);
    }
    if caps.audio_device == Some(true) {
        apply_audio_device(jc, opts);
    }
    if let Some(paths) = &caps.filesystem {
        for p in paths {
            apply_filesystem(p, jc, opts)?;
        }
    }
    if let Some(net) = &caps.network {
        apply_network(net.mode(), jc);
    }
    if let Some(fonts) = &caps.fonts {
        for p in &fonts.paths {
            apply_fonts(p, &fonts.mode, jc, opts);
        }
    }
    if caps.tessera_cas_read == Some(true) {
        apply_tessera_cas_read(jc, opts);
    }
    if caps.usb_hid == Some(true) {
        apply_usb_hid(jc);
    }
    if caps.camera == Some(true) {
        apply_camera(jc);
    }
    if caps.window_management == Some(true) {
        apply_window_management(jc, opts);
    }
    if caps.forum_control == Some(true) {
        apply_forum_control(jc, opts);
    }
    if caps.app_launch == Some(true) {
        apply_app_launch(jc, opts);
    }
    // `net-fetch`: the app asks portcullisd for a fetcher (OpenFetcher), so
    // it reaches portcullisd's socket, as the launcher does. portcullisd
    // gates every verb on the caller's own installed manifest, so the mount
    // grants nothing else.
    // `protected-media` (OpenCdm) reaches it the same way.
    // The file manager opens files in apps through portcullisd (OpenFile,
    // opening-files.md §6.2), which checks it by its uid on every request.
    // The terminal asks for more consoles (Console, homes.md §4) the same way,
    // and Settings lists and changes apps' access (`app-grants`, curia.md §13);
    // an IDE asks for workspace picks and commands (`workspace-exec`).
    // System Monitor asks Usage and QuitApp (`app-usage`), which portcullisd
    // answers only for the system-granted Monitor.
    // An app that opens a file it holds in the person's apps
    // (`open-attachments`: Mail, Archive) sends it as OpenAttachment.
    // Whoever may join Wi-Fi (`network-wifi`: the bar, Settings) may open
    // the network's sign-in window (PortalWindow, atrium-net.md §8.1).
    if (caps.net_fetch == Some(true) || caps.protected_media == Some(true) || caps.removable_files == Some(true)
        || caps.consoles == Some(true) || caps.app_grants == Some(true) || caps.workspaces == Some(true)
        || caps.workspace_exec == Some(true) || caps.network_wifi == Some(true) || caps.app_usage == Some(true)
        || caps.open_attachments == Some(true))
        && caps.app_launch != Some(true) {
        apply_app_launch(jc, opts);
    }
    Ok(())
}

// ── individual translators ────────────────────────────────────

/// `graphics = "vulkan-socket"`: only the Vulkan ICD's connection to Aqueduct.
/// `graphics = "fresco"`: Fresco's client socket (windows, scenes).
/// `graphics = "vulkan"`: that, plus the Vulkan ICD's connection, so
/// third-party Vulkan (atrium-vk-icd) can reach the aqueduct-gpu broker. The
/// broker hands each connection to an executor jail of its own, so the
/// grant is reachability only: the app's draw records and shaders run in
/// that jail, never here or alongside another app's
/// (docs/spec/tier2-robust-access.md §4). The connection goes through this
/// jail's own door, never a socket shared with other jails: the broker is
/// jailed and knows its caller only by the door.
pub fn apply_graphics(value: &str, jc: &mut JailConfig, opts: &BuildOpts) -> Result<(), BuildError> {
    if value == "fresco-socket" {
        apply_client_socket("fresco", jc, opts);
        return Ok(());
    }
    if value == "vulkan-socket" {
        apply_door("aqueduct-gpu", jc);
        return Ok(());
    }
    if value != "fresco" && value != "vulkan" {
        return Err(BuildError::UnsupportedGraphics(value.to_string()));
    }
    apply_socket("fresco.sock", jc, opts);
    /* Fresco needs the GPU cdev too. */
    jc.add_devfs_action("path 'fresco0' unhide");
    if value == "vulkan" {
        apply_door("aqueduct-gpu", jc);
    }
    Ok(())
}

/// `window-management` — the session shell (forum-wm). It connects to Fresco for
/// its own surfaces (declared separately via `graphics = "fresco"`) and, crucially,
/// *serves* the forum-ctl control socket that the chrome apps drive it through. The
/// jail role is to give it that socket path under the shared sockets dir; the actual
/// authority (mediating other apps' windows) is enforced service-side by frescod's
/// peer-cred → app-registry → policy check, not by the jail. See docs/spec/forum.md.
pub fn apply_window_management(jc: &mut JailConfig, opts: &BuildOpts) {
    // window-management is itself granted by REACHABILITY: this mounts frescod's
    // DEDICATED window-management socket (fresco-wm) into the jail — frescod grants
    // the cross-app ops to any connection there, BECAUSE only a jail holding this
    // cap gets the mount. (The shared client/`graphics` socket never grants it.)
    apply_socket("fresco-wm.sock", jc, opts);
    // forum-wm also SERVES forum-ctl to the chrome apps; mount that per-service dir
    // so it can bind there. (The chrome side, apply_forum_control, mounts the same
    // dir — reaching it IS the forum-control capability; the WM reads no policy.)
    apply_socket("forum-ctl.sock", jc, opts);
    // And the status-item socket apps with `status-item` reach it through
    // (forum-status-items.md).
    apply_socket("forum-status.sock", jc, opts);
    // And the capture socket apps with `screen-capture` ask through
    // (screenshot.md §3.2).
    apply_socket("forum-capture.sock", jc, opts);
    // And the settings socket Curia reaches with `display-settings`.
    apply_socket("display-settings.sock", jc, opts);
}

/// `forum-control` — a Forum chrome app (bar/dock/overview). It *connects* to the
/// forum-ctl socket forum-wm serves, to drive layout/focus. Same socket, client end.
/// Holding this cap never lets it touch another app's windows directly: it can only
/// ask forum-wm, which is the sole `window-management` holder.
pub fn apply_forum_control(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("forum-ctl.sock", jc, opts);
}

/// `app-launch` — the app LAUNCHER (Forum's dock). Mounts portcullisd's own
/// socket directory so the holder can ask the daemon for the catalog and request
/// a launch.
///
/// Without this an app that IS the launcher cannot do either job: portcullisd
/// lives at `/atrium/sockets/portcullis/` and nothing else in a jail reaches it.
/// Note what is deliberately NOT mounted — the app tree. The catalog arrives
/// over this socket, so the launcher never gets to read `/var/lib/atrium/apps`,
/// and the daemon stays the one deciding what it may see and start.
pub fn apply_app_launch(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("portcullis.sock", jc, opts);
}

/// Grant a service socket into the jail.
///
/// FreeBSD's `mount_nullfs` refuses to mount a unix-socket node directly ("must be
/// either a file or directory"), so we cannot nullfs-mount the socket *file*.
/// Instead each service owns a DIRECTORY under the shared sockets root — e.g.
/// `/atrium/sockets/fresco/` holding `fresco.sock` — and we nullfs-mount that
/// per-service directory. This stays nullfs-legal AND preserves capability
/// granularity: an app gets only the directories for the caps it holds (a
/// `graphics`-only app never sees `audio/` or `forum-ctl/`). The socket itself,
/// visible through the mounted dir, is connectable from inside the jail (the
/// standard FreeBSD way a jail reaches a host service socket). The canonical
/// in-jail path is `/atrium/sockets/<service>/<service>.sock`
/// (see fresco-client's `default_socket_path`).
pub fn apply_socket(name: &str, jc: &mut JailConfig, opts: &BuildOpts) {
    let service = name.strip_suffix(".sock").unwrap_or(name);
    let src = opts.host_sockets.join(service);
    let dst_in_jail = jc.root_path.join("atrium/sockets").join(service);
    jc.add_mount(&src, &dst_in_jail, "nullfs", &["rw"]);
}

/// Where the launcher makes doors (`portcullis_doors::ROOT`).
pub const HOST_DOORS: &str = "/var/run/atrium-doors";

/// This jail reaches `service` through its own door: the directory the
/// launcher makes for this jail, read-only, where the service's shared
/// directory would be.
fn apply_door(service: &str, jc: &mut JailConfig) {
    let src = PathBuf::from(HOST_DOORS).join(service).join(&jc.name);
    let dst = jc.root_path.join("atrium/sockets").join(service);
    jc.add_mount(&src, &dst, "nullfs", &["ro"]);
    jc.doors.push((service.to_string(), src));
}

/// A client may connect to this service while the service owns its directory.
fn apply_client_socket(service: &str, jc: &mut JailConfig, opts: &BuildOpts) {
    let src = opts.host_sockets.join(service);
    let dst = jc.root_path.join("atrium/sockets").join(service);
    jc.add_mount(&src, &dst, "nullfs", &["ro"]);
}

/// `navigator-broker`: navigatord as the Navigator app (navigator-ui.md
/// §2.3a). The directories of the sockets it serves (its UI's, the page
/// tickets') and of those it uses: frescod's chrome channel (it opens the
/// UI's connection and names the page's origin) and activation socket (it
/// spends the prompt row's presses), limend (it opens the UI's limend
/// connection), portcullisd (its converter and fetcher jails) and Arca
/// (cookies for sites that know you, through the couriers), and Monstrator
/// (hand-offs, opening-links.md §7), and opifexd (read-only: the
/// open-an-app prompt's publisher and capabilities, §6.4). No network:
/// pages come through the fetcher jails.
pub fn apply_navigator_broker(jc: &mut JailConfig, opts: &BuildOpts) {
    for s in ["navigator", "navigator-page", "fresco-chrome", "fresco-activation", "limen", "portcullis", "arca", "arca-courier", "sigillum", "monstrator", "opifex"] {
        apply_socket(s, jc, opts);
    }
}

/// `audio`: choragusd's playback socket directory (`audio/`), and nothing else.
///
/// ★★ No `/dev/dsp*` or `/dev/mixer*` in any app jail (lyra-v1.md §3,
/// decision 2). Only lyrad holds the device. An app that could open the codec
/// itself would bypass Choragus — its identity check, the
/// `microphone`/`audio-monitor` split, ducking, per-app volume and the seat —
/// and with `microphone` it could record with no one in between. Samples
/// reach lyrad through the shared-memory ring Choragus brokers over the socket.
///
/// Each audio capability has its own socket directory, so the socket an app
/// reaches caps what choragusd lets it do (choragus::identity), on top of the
/// user's grant.
pub fn apply_audio(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("audio.sock", jc, opts);
}

/// `microphone`: choragusd's capture socket (`audio-capture/`). No device node.
pub fn apply_microphone(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("audio-capture.sock", jc, opts);
}

/// `audio-monitor`: choragusd's monitor socket (`audio-monitor/`), the one way
/// to hear the system mix or another app's stream.
pub fn apply_audio_monitor(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("audio-monitor.sock", jc, opts);
}

/// `audio-control`: choragusd's volume-control socket (`audio-control/`), for
/// the volume UI. It carries levels and app names, never samples.
pub fn apply_audio_control(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("audio-control.sock", jc, opts);
}

/// `media-control`: choragusd's now-playing socket (`media-control/`), for
/// Forum and the lock screen. It carries the active media session's app,
/// state and (opt-in) title, and its actions; never samples or levels.
pub fn apply_media_control(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("media-control.sock", jc, opts);
}

/// `audio-device`: choragusd's socket for output device drivers
/// (`audio-device/`, lyra-external-device.md), for vinculum-audio: it adds an
/// output and reads that output's mix, nothing else.
pub fn apply_audio_device(jc: &mut JailConfig, opts: &BuildOpts) {
    apply_socket("audio-device.sock", jc, opts);
}

pub fn apply_filesystem(spec: &str, jc: &mut JailConfig, opts: &BuildOpts) -> Result<(), BuildError> {
    /* `~/foo` → opts.user_home/foo on host; → /home/<user>/foo in jail.
     * `/abs/path` → /abs/path on both sides. */
    let (host_path, in_jail) = if let Some(rest) = spec.strip_prefix("~/") {
        (opts.user_home.join(rest),
         PathBuf::from(format!("/home/{}", opts.user_name)).join(rest))
    } else if spec.starts_with('/') {
        (PathBuf::from(spec), PathBuf::from(spec))
    } else {
        return Err(BuildError::UnresolvedFilesystemPath(spec.to_string()));
    };
    let dst = jc.root_path.join(in_jail.strip_prefix("/").unwrap_or(&in_jail));
    jc.add_mount(&host_path, &dst, "nullfs", &["rw"]);
    Ok(())
}

pub fn apply_fonts(path: &str, mode: &str, jc: &mut JailConfig, _opts: &BuildOpts) {
    let src = PathBuf::from(path);
    let dst = jc.root_path.join(path.strip_prefix('/').unwrap_or(path));
    let opts = if mode == "read-only" { "ro" } else { "rw" };
    // Fonts are data: nothing in the folder is ever run. (nosuid is how jaild mounts every
    // nullfs into an app jail already.)
    jc.add_mount(&src, &dst, "nullfs", &[opts, "noexec"]);
}

pub fn apply_network(net: NetworkCap, jc: &mut JailConfig) {
    /* ★★ Both non-full modes are `vnet=new`: an own network stack with nothing
     * moved in. The old "no network" recipe (ip4=disable, ip6=disable) left the
     * jail on the HOST's stack, where it could still list the host's
     * interfaces and read their real MACs — a machine fingerprint
     * (portcullis.md §9.1c). And vnet cannot be combined with ip4/ip6
     * settings at all: "vnet jails cannot have IP address restrictions". */
    match net {
        NetworkCap::None => {
            /* Only the jail's own lo0, down. Nothing to reach, nothing to read. */
            jc.set("vnet", Value::Symbolic("new".into()));
            jc.set("allow.raw_sockets", Value::Bool(false));
        }
        NetworkCap::Loopback => {
            /* ★ The jail's OWN lo0, brought up from the host after creation
             * and before the app starts (jail(8) runs exec.created there).
             * The previous recipe set ip4.addr/ip6.addr on a vnet jail, which
             * the kernel refuses — measured: this capability never launched. */
            jc.set("vnet", Value::Symbolic("new".into()));
            jc.set("exec.created", Value::String(format!(
                "ifconfig -j {n} lo0 inet 127.0.0.1/8 up && ifconfig -j {n} lo0 inet6 ::1/128",
                n = jc.name)));
            jc.set("allow.raw_sockets", Value::Bool(false));
        }
        NetworkCap::Full => {
            /* ★★ An own stack with a point-to-point epair from jaild (network.md
             * §0) — NOT `vnet = inherit`, which put the app on the host's stack
             * where it could read the real MACs and reach the host. jaild builds
             * the epair from the request. The MAC is filled in by build(). */
            jc.set("vnet", Value::Symbolic("new".into()));
            jc.set("allow.raw_sockets", Value::Bool(false));
            jc.needs_routed_net = Some(String::new());
        }
    }
}

pub fn apply_tessera_cas_read(jc: &mut JailConfig, _opts: &BuildOpts) {
    /* Trusted services only — gated by policy at portcullisd, not
     * here. Mount the host's Tessera CAS read-only. */
    let src = PathBuf::from("/var/lib/tessera/cas");
    let dst = jc.root_path.join("atrium/cas");
    jc.add_mount(&src, &dst, "nullfs", &["ro"]);
}

pub fn apply_usb_hid(jc: &mut JailConfig) {
    jc.add_devfs_action("path 'input/event*' unhide");
}

pub fn apply_camera(jc: &mut JailConfig) {
    jc.add_devfs_action("path 'video*' unhide");
}


// ── tests ─────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> BuildOpts {
        BuildOpts {
            root_path:    PathBuf::from("/var/lib/atrium/jails/test"),
            host_sockets: PathBuf::from("/atrium/sockets"),
            user_home:    PathBuf::from("/home/alice"),
            user_name:    "alice".into(),
            devfs_ruleset: crate::APP_DEVFS_RULESET,
            instance: None,
            persist: true,
            host_identity: portcullis_identity::derive(&[7u8; 32], "org.atrium.test"),
            sysfil: None,
        }
    }

    fn jc() -> JailConfig {
        JailConfig::new("test".into(), PathBuf::from("/var/lib/atrium/jails/test"))
    }

    #[test]
    fn an_ide_reaches_the_install_sheet_and_a_plain_app_does_not() {
        let sheet = PathBuf::from("/atrium/sockets/opifex-sheet");
        let mut caps = Capabilities::default();
        let mut j = jc();
        apply_all(&caps, &mut j, &opts()).unwrap();
        assert!(!j.mounts.iter().any(|m| m.src == sheet));
        caps.workspace_exec = Some(true);
        let mut j = jc();
        apply_all(&caps, &mut j, &opts()).unwrap();
        assert!(j.mounts.iter().any(|m| m.src == sheet), "{:?}", j.mounts);
    }

    #[test]
    fn screen_capture_reaches_forum_wm_read_only() {
        let dir = PathBuf::from("/atrium/sockets/forum-capture");
        let mut caps = Capabilities::default();
        let mut j = jc();
        apply_all(&caps, &mut j, &opts()).unwrap();
        assert!(!j.mounts.iter().any(|m| m.src == dir), "no grant, no socket");
        caps.screen_capture = Some(true);
        let mut j = jc();
        apply_all(&caps, &mut j, &opts()).unwrap();
        let m = j.mounts.iter().find(|m| m.src == dir).expect("the capture socket");
        assert_eq!(m.opts, ["ro"], "the app can't touch forum-wm's socket file");
    }

    #[test]
    fn alarms_reach_praeco_read_only() {
        let dir = PathBuf::from("/atrium/sockets/praeco-alarm");
        let mut caps = Capabilities::default();
        let mut j = jc();
        apply_all(&caps, &mut j, &opts()).unwrap();
        assert!(!j.mounts.iter().any(|m| m.src == dir), "no grant, no socket");
        caps.alarms = Some(true);
        let mut j = jc();
        apply_all(&caps, &mut j, &opts()).unwrap();
        let m = j.mounts.iter().find(|m| m.src == dir).expect("the alarm socket");
        assert_eq!(m.opts, ["ro"]);
        // The lock screen draws them.
        let lock = Capabilities { alarm_surface: Some(true), ..Capabilities::default() };
        let mut j = jc();
        apply_all(&lock, &mut j, &opts()).unwrap();
        assert!(j.mounts.iter().any(|m| m.src == dir && m.opts == ["ro"]), "the lock screen reaches the alarm socket");
        // The shelf draws the cards.
        let shelf = Capabilities { notification_shelf: Some(true), ..Capabilities::default() };
        let mut j = jc();
        apply_all(&shelf, &mut j, &opts()).unwrap();
        assert!(j.mounts.iter().any(|m| m.src == dir && m.opts == ["ro"]), "the shelf reaches the alarm socket");
    }

    #[test]
    fn graphics_fresco_mounts_socket_and_unhides_dev() {
        let mut j = jc();
        apply_graphics("fresco", &mut j, &opts()).unwrap();
        assert_eq!(j.mounts.len(), 1);
        // Per-service DIRECTORY mount (nullfs can't mount the socket node itself).
        assert_eq!(j.mounts[0].src,
            PathBuf::from("/atrium/sockets/fresco"));
        assert_eq!(j.mounts[0].dst,
            PathBuf::from("/var/lib/atrium/jails/test/atrium/sockets/fresco"));
        assert_eq!(j.devfs_actions.len(), 1);
        assert!(j.devfs_actions[0].line.contains("fresco0"));
    }

    #[test]
    fn vulkan_reaches_the_gpu_broker_through_this_jails_own_door() {
        for profile in ["vulkan", "vulkan-socket"] {
            let mut j = jc();
            apply_graphics(profile, &mut j, &opts()).unwrap();
            let door = PathBuf::from("/var/run/atrium-doors/aqueduct-gpu/test");
            let m = j.mounts.last().unwrap();
            assert_eq!((&m.src, &m.dst), (&door, &PathBuf::from("/var/lib/atrium/jails/test/atrium/sockets/aqueduct-gpu")));
            assert_eq!(m.opts, ["ro"], "{profile}: the door is not the jail's to change");
            assert_eq!(j.doors, [("aqueduct-gpu".to_string(), door)]);
            // A launcher whose jail has another name takes the door there.
            j.name_doors("app-test--7");
            let named = PathBuf::from("/var/run/atrium-doors/aqueduct-gpu/app-test--7");
            assert_eq!(j.mounts.last().unwrap().src, named);
            assert_eq!(j.doors, [("aqueduct-gpu".to_string(), named)]);
            assert!(!j.mounts.iter().any(|m| m.src == PathBuf::from("/atrium/sockets/aqueduct-gpu")),
                    "{profile}: the socket every jail shares is mounted");
        }
    }

    #[test]
    fn gpu_access_mounts_only_the_read_only_channel() {
        let mut caps = Capabilities::default();
        caps.gpu = Some(portcullis_toml::GpuCaps { access: false });
        let mut jail = jc();
        apply_all(&caps, &mut jail, &opts()).unwrap();
        assert!(jail.mounts.is_empty());
        caps.gpu = Some(portcullis_toml::GpuCaps { access: true });
        apply_all(&caps, &mut jail, &opts()).unwrap();
        assert_eq!(jail.mounts.len(), 1);
        assert_eq!(jail.mounts[0].src, opts().host_sockets.join("fresco-gpu"));
        assert_eq!(jail.mounts[0].dst, jail.root_path.join("atrium/sockets/fresco-gpu"));
        assert_eq!(jail.mounts[0].fstype, "nullfs");
        assert_eq!(jail.mounts[0].opts, ["ro"]);
        assert!(jail.devfs_actions.is_empty());
    }

    #[test]
    fn graphics_bad_value_rejected() {
        let mut j = jc();
        let err = apply_graphics("metal", &mut j, &opts()).unwrap_err();
        assert!(matches!(err, BuildError::UnsupportedGraphics(_)));
    }

    #[test]
    fn window_management_mounts_forum_ctl_socket() {
        let mut j = jc();
        apply_window_management(&mut j, &opts());
        // Three per-service dir mounts: the dedicated wm socket (reachability =
        // the window-management grant), forum-ctl (which the WM serves to
        // chrome), forum-status (which the WM serves, so it must reach it) and
        // display-settings (which it serves to Curia).
        assert_eq!(j.mounts.len(), 5);
        let srcs: Vec<_> = j.mounts.iter().map(|m| m.src.clone()).collect();
        assert!(srcs.contains(&PathBuf::from("/atrium/sockets/fresco-wm")));
        assert!(srcs.contains(&PathBuf::from("/atrium/sockets/forum-ctl")));
        assert!(srcs.contains(&PathBuf::from("/atrium/sockets/forum-status")));
        assert!(srcs.contains(&PathBuf::from("/atrium/sockets/display-settings")));
        assert!(srcs.contains(&PathBuf::from("/atrium/sockets/forum-capture")));
    }

    #[test]
    fn app_launch_mounts_the_portcullis_socket_and_not_the_app_tree() {
        let mut j = jc();
        apply_app_launch(&mut j, &opts());
        assert_eq!(j.mounts.len(), 1);
        assert_eq!(j.mounts[0].src, PathBuf::from("/atrium/sockets/portcullis"));
        assert_eq!(j.mounts[0].dst,
            PathBuf::from("/var/lib/atrium/jails/test/atrium/sockets/portcullis"));
        // The point of routing the catalog through the daemon: the launcher gets
        // the socket and NOT the app tree. If this ever starts mounting
        // /var/lib/atrium/apps, the capability has quietly become much broader.
        assert!(!j.mounts.iter().any(|m| m.src.starts_with("/var/lib/atrium/apps")));
    }

    /// The chrome caps must NOT drag the launcher grant in with them: a bar that
    /// only drives the WM has no business reaching portcullisd.
    #[test]
    fn app_usage_reaches_portcullisd() {
        let mut j = jc();
        let mut caps = Capabilities::default();
        caps.app_usage = Some(true);
        apply_all(&caps, &mut j, &opts()).expect("apply");
        assert!(j.mounts.iter().any(|m| m.src == PathBuf::from("/atrium/sockets/portcullis")));
    }

    #[test]
    fn open_attachments_reaches_portcullisd() {
        let mut j = jc();
        let mut caps = Capabilities::default();
        caps.open_attachments = Some(true);
        apply_all(&caps, &mut j, &opts()).expect("apply");
        assert!(j.mounts.iter().any(|m| m.src == PathBuf::from("/atrium/sockets/portcullis")));
    }

    #[test]
    fn forum_control_alone_does_not_reach_portcullisd() {
        let mut j = jc();
        apply_forum_control(&mut j, &opts());
        assert!(!j.mounts.iter().any(|m| m.src == PathBuf::from("/atrium/sockets/portcullis")));
    }

    #[test]
    fn forum_control_mounts_forum_ctl_socket() {
        let mut j = jc();
        apply_forum_control(&mut j, &opts());
        assert_eq!(j.mounts.len(), 1);
        assert_eq!(j.mounts[0].src, PathBuf::from("/atrium/sockets/forum-ctl"));
    }

    #[test]
    fn clipboard_mounts_one_socket() {
        let mut j = jc();
        apply_socket("clipboard.sock", &mut j, &opts());
        assert_eq!(j.mounts.len(), 1);
        assert_eq!(j.mounts[0].src, PathBuf::from("/atrium/sockets/clipboard"));
    }

    #[test]
    fn filesystem_home_relative_resolves() {
        let mut j = jc();
        apply_filesystem("~/Documents", &mut j, &opts()).unwrap();
        assert_eq!(j.mounts[0].src, PathBuf::from("/home/alice/Documents"));
        assert!(j.mounts[0].dst.ends_with("home/alice/Documents"));
    }

    #[test]
    fn filesystem_absolute_passes_through() {
        let mut j = jc();
        apply_filesystem("/usr/share/myapp", &mut j, &opts()).unwrap();
        assert_eq!(j.mounts[0].src, PathBuf::from("/usr/share/myapp"));
        assert!(j.mounts[0].dst.ends_with("usr/share/myapp"));
    }

    /// ★ No network = an own, empty vnet: no host interface or MAC visible.
    /// And NO ip4/ip6 settings — the kernel refuses them on a vnet jail.
    #[test]
    fn network_none_is_an_empty_vnet() {
        let mut j = jc();
        apply_network(NetworkCap::None, &mut j);
        let vnet = j.params.iter().find(|(k, _)| k == "vnet").unwrap();
        assert!(matches!(&vnet.1, Value::Symbolic(s) if s == "new"));
        for k in ["ip4", "ip6", "ip4.addr", "ip6.addr"] {
            assert!(!j.has_set(k), "{k} set on a vnet jail — jail(8) refuses it");
        }
    }

    /// ★ Loopback = an own vnet whose lo0 is configured from the host after
    /// creation. The old test pinned ip4.addr on a vnet jail — the exact
    /// recipe the kernel refuses — and passed while the capability could
    /// never launch.
    #[test]
    fn network_loopback_brings_up_the_jails_own_lo0() {
        let mut j = jc();
        apply_network(NetworkCap::Loopback, &mut j);
        let vnet = j.params.iter().find(|(k, _)| k == "vnet").unwrap();
        assert!(matches!(&vnet.1, Value::Symbolic(s) if s == "new"));
        assert!(!j.has_set("ip4.addr") && !j.has_set("ip6.addr"));
        let c = j.params.iter().find(|(k, _)| k == "exec.created").unwrap();
        assert!(matches!(&c.1, Value::String(s)
            if s.contains(&format!("ifconfig -j {} lo0 inet 127.0.0.1/8 up", j.name))), "{:?}", c.1);
    }

    #[test]
    fn network_full_is_an_own_stack_pending_a_routed_net() {
        let mut j = jc();
        apply_network(NetworkCap::Full, &mut j);
        let vnet = j.params.iter().find(|(k, _)| k == "vnet").unwrap();
        assert!(matches!(&vnet.1, Value::Symbolic(s) if s == "new"), "never inherit the host stack");
        assert!(j.needs_routed_net.is_some());
        assert!(!j.has_set("vnet.interface"), "attached only once jaild has allocated it");
    }

    #[test]
    fn fonts_readonly() {
        let mut j = jc();
        apply_fonts("/usr/share/fonts", "read-only", &mut j, &opts());
        assert_eq!(j.mounts[0].opts, vec!["ro", "noexec"]);
    }

    #[test]
    fn camera_unhides_video_devnode() {
        let mut j = jc();
        apply_camera(&mut j);
        assert!(j.devfs_actions[0].line.contains("video"));
    }
}
