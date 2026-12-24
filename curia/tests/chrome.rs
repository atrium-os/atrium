//! Headless Atrium Signature Chrome tests for `curia` (System Settings)
//! per `docs/design/atrium-visual-language.md` §17 and Wave 2 audit #500.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use atrium_chrome::{CommandPaletteState, HEADER_BAR_H, STATUS_BAR_H};
use atrium_devices::{Device, Owner};
use atrium_netconf::{Iface, Link, Nearby, Online, Profile, Status as NetStatus, Target};
use crypta_ctl::{Ask, Details as VpnDetails, Field, FieldKind, Form, Kind as VpnKind, Net, Profile as VpnProfile, Scope, State as VpnState, Tunnel};
use curia::apps::{AppsPage, Got as AppsGot};
use curia::bluetooth::BtPage;
use curia::devices::DevPage;
use curia::display::{DispPage, Got as DispGot, Snapshot as DispSnapshot};
use curia::network::{Got as NetGot, NetPage};
use curia::printers::{Got as PrintGot, PrintersPage};
use curia::secure_boot::{FirmwareMode, SecureBootSection, SecureBootStatus};
use curia::sound::SoundPage;
use curia::view::{with, with_apps, with_bt, with_devs, with_disp, with_sound, CuriaView, Which};
use curia::vpn::{Got as VpnGot, VpnPage};
use fresco_protocol::{WmDisplayMode, WmOutput, WmRect};
use lyra_protocol::wire::{AppEntry, FromControl, Output, Role, VolumeMode};
use pergola::geom::Rect;
use pergola::node::{Node, NodeTree};
use pergola::text_edit::TextEdit;
use pergola::theme::{font, Semantic};
use pergola::widgets::{phosphor, CredentialField};
use pergola::{App, Event, Key, KeyEventKind, Modifiers, Mutable};
use portcullis_ipc::{AccessBy, AccessEntry, Response as PortResponse, WorkspaceCredential, WorkspaceCredentialKind, WorkspaceInfo};
use prelum_proto::print::Printer;
use vinculum_control::{Addr, DeviceInfo, Event as BtEvent, Prompt as BtPrompt};

fn build_app(which: Which, size: (f32, f32)) -> (App<CuriaView>, CuriaView, Arc<AtomicBool>) {
    let dirty = Arc::new(AtomicBool::new(true));
    macro_rules! m {
        ($v:expr) => {
            Mutable::with_dirty($v, dirty.clone())
        };
    }
    let cred = CredentialField::wifi_passphrase(m!(Default::default()));
    let vpn_cred = CredentialField::vpn_secret(m!(Default::default()));
    let view = CuriaView {
        updates: m!(Default::default()),
        updates_scroll: m!(Default::default()),
        workspaces: m!(Default::default()),
        workspace_scroll: m!(Default::default()),
        which: m!(which),
        page: m!(NetPage::new()),
        devs: m!(DevPage::default()),
        dev_scroll: m!(Default::default()),
        secure_boot: m!(SecureBootSection::default()),
        sb_confirm: m!(Default::default()),
        gpu_trial: m!(Default::default()),
        security_keys: m!(Default::default()),
        sk_name: m!(Default::default()),
        fde: m!(Default::default()),
        fde_pin: m!(Default::default()),
        disp: m!(DispPage::new()),
        disp_scroll: m!(Default::default()),
        power: m!(Default::default()),
        power_scroll: m!(Default::default()),
        sound: m!(SoundPage::default()),
        sound_scroll: m!(Default::default()),
        game_mode: m!(curia::game_mode::GameModePage::new()),
        game_mode_scroll: m!(Default::default()),
        apps: m!(AppsPage::default()),
        apps_scroll: m!(Default::default()),
        bt: m!(BtPage::default()),
        bt_scroll: m!(Default::default()),
        bt_code: m!(Default::default()),
        persona_field: m!(Default::default()),
        persona_scroll: m!(Default::default()),
        net_fields: std::array::from_fn(|_| m!(Default::default())),
        net_scroll: m!(Default::default()),
        cred,
        size: m!(size),
        printers: m!(PrintersPage::default()),
        printers_scroll: m!(Default::default()),
        backup: m!(Default::default()),
        backup_scroll: m!(Default::default()),
        printer_fields: std::array::from_fn(|_| m!(Default::default())),
        vpn: m!(VpnPage::default()),
        vpn_scroll: m!(Default::default()),
        vpn_fields: std::array::from_fn(|_| m!(Default::default())),
        vpn_cred,
        palette: CommandPaletteState::with_dirty(dirty.clone()),
    };
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    app.tick();
    (app, view, dirty)
}

fn texts(tree: &NodeTree) -> Vec<String> {
    tree.iter()
        .filter_map(|(_, n)| match n {
            Node::Text { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn approx_color(a: pergola::Color, b: pergola::Color) -> bool {
    (a.r - b.r).abs() <= 1e-3
        && (a.g - b.g).abs() <= 1e-3
        && (a.b - b.b).abs() <= 1e-3
        && (a.a - b.a).abs() <= 1e-3
}

/// Counts solid `accent_fill` CTA rects in the scene (ignoring tiny 1px hairlines).
fn count_accent_fill_ctas(tree: &NodeTree, theme: Semantic) -> usize {
    let af = theme.accent_fill();
    tree.iter()
        .filter(|(_, n)| match n {
            Node::Rect { rect, fill, .. } => {
                approx_color(*fill, af) && rect.w() >= 20.0 && rect.h() >= 16.0
            }
            _ => false,
        })
        .count()
}

/// Asserts ZERO non-caret `Node::Rect`s misuse `theme.accent_fg()` as a fill.
fn assert_no_accent_fg_fill_misuse(tree: &NodeTree, theme: Semantic, label: &str) {
    let afg = theme.accent_fg();
    for (_, node) in tree.iter() {
        if let Node::Rect { rect, fill, .. } = node {
            if approx_color(*fill, afg) && rect.w() > 2.0 {
                let is_dark_mark = theme.mode == pergola::theme::Mode::Dark
                    && (approx_color(*fill, theme.accent_mark())
                        || approx_color(*fill, theme.focus_ring()));
                let is_border_or_ring = tree.iter().any(|(_, other)| {
                    matches!(
                        other,
                        Node::Rect { rect: ir, fill: ifill, .. }
                            if !approx_color(*ifill, afg)
                                && ir.x() > rect.x() + 0.5
                                && ir.x() <= rect.x() + 3.5
                                && ir.y() > rect.y() + 0.5
                                && ir.y() <= rect.y() + 3.5
                                && (rect.w() - ir.w() - 2.0 * (ir.x() - rect.x())).abs() <= 0.5
                                && (rect.h() - ir.h() - 2.0 * (ir.y() - rect.y())).abs() <= 0.5
                    )
                });
                let is_tiny_mark =
                    (rect.w() <= 16.0 && rect.h() <= 16.0) || rect.w() <= 4.0 || rect.h() <= 4.0;
                if !(is_dark_mark && (is_border_or_ring || is_tiny_mark)) {
                    panic!("{label}: misused theme.accent_fg() as a rect fill at {rect:?}");
                }
            }
        }
    }
}

/// Verifies no `Node::Text` contains Unicode UI symbols missing from `IBMPlexSans.ttf`.
fn assert_no_missing_unicode_ui_glyphs(tree: &NodeTree, label: &str) {
    const FORBIDDEN: &[char] = &['\u{2304}', '\u{25B8}', '\u{25BE}', '\u{25C2}', '\u{2261}', '\u{2715}'];
    for (_, n) in tree.iter() {
        if let Node::Text { content, .. } = n {
            for &ch in FORBIDDEN {
                assert!(
                    !content.contains(ch),
                    "{label}: Node::Text {content:?} contains U+{:04X} (missing from IBMPlexSans.ttf)",
                    ch as u32
                );
            }
        }
    }
}

/// Asserts strict §17 font atlas page discipline: `<= 7` pages total and every
/// text node pinned to `ICONS` {14, 16, 20}, `SANS` {11, 13, 15}, `MONO` {13}.
fn assert_atlas_budget(tree: &NodeTree, label: &str) {
    let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
    for (_, node) in tree.iter() {
        if let Node::Text { style, content, .. } = node {
            let sz_q = (style.size * 10.0).round() as i32;
            match style.family.as_str() {
                font::ICONS => {
                    assert!(
                        matches!(sz_q, 140 | 160 | 200),
                        "{label}: ICONS {content:?} uses unpinned size {}",
                        style.size
                    );
                }
                font::SANS => {
                    assert!(
                        matches!(sz_q, 110 | 130 | 150),
                        "{label}: SANS {content:?} uses unpinned size {}",
                        style.size
                    );
                }
                font::MONO => {
                    assert_eq!(
                        sz_q, 130,
                        "{label}: MONO {content:?} uses unpinned size {}",
                        style.size
                    );
                }
                other => panic!("{label}: unexpected font family {other:?}"),
            }
            pages.insert((style.family.clone(), sz_q));
        }
    }
    assert!(
        pages.len() <= 7,
        "{label}: exceeded 7 font atlas pages ({}): {pages:?}",
        pages.len()
    );
}

/// Verifies `HeaderBar` has strictly zero horizontal overlap between left
/// identity (`AppMark` + active title) and right cluster (`Search…` pill +
/// Refresh icon), and zero `accent_fill` inside the header strip.
fn assert_header_zero_overlap(tree: &NodeTree, theme: Semantic, w: f32, title: &str, label: &str) {
    // 0 accent_fill rects in header strip.
    let af = theme.accent_fill();
    for (_, n) in tree.iter() {
        if let Node::Rect { rect, fill, .. } = n {
            if rect.y() < HEADER_BAR_H && approx_color(*fill, af) && rect.w() >= 10.0 {
                panic!("{label}: unexpected accent_fill rect in HeaderBar at {rect:?}");
            }
        }
    }
    // Locate title text in header (y < HEADER_BAR_H).
    let title_r: Rect = tree
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if rect.y() < HEADER_BAR_H && content == title => {
                Some(*rect)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("{label}: HeaderBar title {title:?} missing"));
    let search_r: Rect = tree
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if rect.y() < HEADER_BAR_H && content == "Search…" => {
                Some(*rect)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("{label}: HeaderBar Search… pill missing"));
    let refresh_r: Rect = tree
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. }
                if rect.y() < HEADER_BAR_H && *content == phosphor::ARROWS_CLOCKWISE.to_string() =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("{label}: HeaderBar Refresh icon missing"));

    let left_end = title_r.x() + title_r.w();
    assert!(
        left_end + 8.0 < search_r.x(),
        "{label}: HeaderBar left title end ({left_end}) overlaps Search… pill ({})",
        search_r.x()
    );
    assert!(
        search_r.x() + search_r.w() < refresh_r.x(),
        "{label}: HeaderBar Search… ({}) overlaps Refresh ({})",
        search_r.x() + search_r.w(),
        refresh_r.x()
    );
    assert!(
        refresh_r.x() + refresh_r.w() <= w,
        "{label}: HeaderBar Refresh clips right edge ({w})"
    );
}

fn populate_all_pages(v: &CuriaView) {
    // 1. Network: connected Wi-Fi + captive portal + wired 802.1X + nearby + passphrase open + saved + details with IP/DNS editing.
    with(&v.page, |p| {
        p.take_wants();
        p.apply(NetGot::Status(Some(NetStatus {
            link: Link::Wifi,
            online: Online::Captive,
            metered: false,
            bars: Some(3),
            ssid: Some(b"home".to_vec()),
            portal: Some("https://portal.example".into()),
        })));
        p.apply(NetGot::Profiles(Ok(vec![Profile {
            ssid: b"home".to_vec(),
            open: false,
            wpa3_only: false,
            mac: "network".into(),
            auto: true,
            prio: 2,
            metered: true,
            manual: None,
            enterprise: false,
        }])));
        p.apply(NetGot::Nearby(Ok(vec![
            Nearby { ssid: b"home".to_vec(), security: "wpa2".into(), bars: 3, known: true },
            Nearby { ssid: b"cafe".to_vec(), security: "wpa3".into(), bars: 2, known: false },
        ])));
        p.apply(NetGot::Details(Ok(vec![Iface {
            name: "em0".into(),
            wifi: false,
            link: "up".into(),
            addr: Some("192.168.1.9/24".into()),
            router: Some("192.168.1.1".into()),
            dns: vec!["9.9.9.9".into()],
            mac: String::new(),
            addrs6: vec![],
            dns6: vec![],
            online: Online::Yes,
            metered: false,
            egress: true,
            manual: None,
            dot1x: Some("needed".into()),
            dot1x_why: None,
        }])));
        p.pick(b"cafe");
        p.toggle_details();
        p.edit_ip(Target::Wired("em0".into()));
    });

    // 2. Bluetooth: on + paired + 2 nearby + active confirm prompt.
    let a = |n: u8| Addr { bytes: [0xC0, 1, 2, 3, 4, n], random: true };
    with_bt(&v.bt, |p| {
        p.connected();
        p.apply(BtEvent::Ok);
        p.apply(BtEvent::Status {
            ready: true,
            powered: true,
            address: Some(Addr { bytes: [0, 0x1B, 0xDC, 1, 2, 3], random: false }),
            scanning: false,
            pairable: true,
            agents: 1,
            connections: 1,
        });
        p.apply(BtEvent::Devices {
            devices: vec![DeviceInfo {
                address: a(1),
                identity: None,
                name: "Keys".into(),
                authenticated: true,
                secure_connections: true,
                keyboard_allowed: true,
                connected: true,
                battery: Some(85),
            }],
        });
        p.apply(BtEvent::Found { address: a(2), name: Some("Mouse".into()), rssi: -60, class_of_device: None });
        p.apply(BtEvent::Found { address: a(3), name: Some("Headset".into()), rssi: -65, class_of_device: None });
        p.pair(a(2));
        p.apply(BtEvent::Prompt { address: a(2), prompt: BtPrompt::Confirm { number: Some(123_456) } });
    });

    // 3. Display: dark + 130% text + 2 monitors + resolution list open.
    let out = |n: u32, x: i32| WmOutput {
        output: n,
        identity: 9 + n as u64,
        rect: WmRect { x, y: 0, w: 1920, h: 1080 },
        refresh_mhz: 60000,
        present: true,
        scale_milli: 1000,
        auto_scale_milli: 1000,
        ui_size_milli: 1000,
        ui_size_set: false,
        internal: false,
        mirror_of: 0,
        width_mm: 0,
        height_mm: 0,
        flapping: false,
    };
    with_disp(&v.disp, |p| {
        p.apply(DispGot::State(Ok(DispSnapshot {
            dark: true,
            text_size: 1300,
            dock_mode: forum_ctl::DockMode::AutoHide,
            dock_size_pct: 10,
            outputs: vec![out(0, 0), out(1, 1920)],
            modes: vec![
                WmDisplayMode { width: 1920, height: 1080, refresh_mhz: 60000, preferred: true },
                WmDisplayMode { width: 1280, height: 720, refresh_mhz: 60000, preferred: false },
            ],
            current: 0,
        })));
    });

    // 4. Sound: muted master + 2 outputs + 2 playing apps (one muted).
    with_sound(&v.sound, |p| {
        p.connected();
        p.apply(FromControl::Apps {
            master: 0.65,
            master_muted: true,
            apps: vec![
                AppEntry {
                    app_id: "org.atrium.player".into(),
                    label: "Video".into(),
                    role: Role::Media,
                    volume: 0.8,
                    muted: true,
                    streams: 1,
                    spatial: true,
                },
                AppEntry {
                    app_id: "org.atrium.mail".into(),
                    label: "Alerts".into(),
                    role: Role::Media,
                    volume: 0.5,
                    muted: false,
                    streams: 1,
                    spatial: false,
                },
            ],
        });
        p.apply(FromControl::Outputs {
            current: 1,
            outputs: vec![
                Output { id: 1, name: "Speakers".into(), volume: VolumeMode::Digital, volume_setting: None, hw_volume: false, balance: 0.0, channels: 2, spatial: true },
                Output { id: 2, name: "Headphones".into(), volume: VolumeMode::Digital, volume_setting: None, hw_volume: false, balance: 0.0, channels: 2, spatial: false },
            ],
        });
    });

    // 5. Devices + Secure Boot (SetupMode == 1 awaiting typed confirmation).
    with_devs(&v.devs, |d| {
        d.apply(Ok(vec![
            Device { name: "uhub0".into(), id: 1, bus: "usb".into(), parent: "root".into(), ids: String::new(), owner: Owner::Kernel { driver: "uhub".into(), note: None } },
            Device { name: "ugen0.3:0".into(), id: 2, bus: "usb".into(), parent: "uhub0".into(), ids: "intclass=0x06".into(), owner: Owner::Nobody { why: "no driver".into() } },
        ]));
    });
    curia::secure_boot::with_sb(&v.secure_boot, |s| {
        s.apply_status(Ok(SecureBootStatus {
            tpm_present: true,
            tier: "M".into(),
            interface: "crb".into(),
            secure_boot_on: Some(false),
            firmware_mode: FirmwareMode::SetupMode,
            atrium_enrolled: false,
            microsoft_cas_preserved: false,
            pk_archived_in_arca: false,
            detail: None,
        }));
        s.begin_enrol();
    });

    // 6. Apps + Personas: 3 apps (2 unapproved with Allow!), 2 named personas.
    let app_e = |id: &str, name: &str, by, missing: Vec<String>| AccessEntry {
        id: id.into(),
        name: name.into(),
        by,
        asks: vec!["Play audio".into()],
        missing,
        yours: None,
        restricted: vec![],
        settings: true,
        background: None,
        listen: None,
    };
    with_apps(&v.apps, |p| {
        p.apply(AppsGot::List(Ok(vec![
            app_e("org.example.one", "Recorder", None, vec!["Play audio".into()]),
            app_e("org.example.two", "Notes", None, vec!["Play audio".into()]),
            app_e("org.atrium.player", "Player", Some(AccessBy::You), vec![]),
        ])));
        p.apply(AppsGot::Crossings(Ok((
            vec![("work".into(), "amber".into()), ("school".into(), "blue".into())],
            vec![],
        ))));
    });

    // 7. App updates.
    v.updates.set(curia::app_updates::Page {
        rows: vec![
            opifex::health::AppStatus {
                id: "org.atrium.reader".into(),
                version: "1".into(),
                publisher: "Atrium".into(),
                source: "catalog:Atrium".into(),
                update: Some("2".into()),
                notes: vec!["Security update available".into()],
                ..Default::default()
            },
            opifex::health::AppStatus {
                id: "org.atrium.mail".into(),
                version: "3".into(),
                publisher: "Atrium".into(),
                source: "catalog:Atrium".into(),
                update: None,
                notes: vec![],
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    // Backup: a disk backing up Personal (one folder's versions open, Stop
    // asking) and offering Work, and an older read-only copy.
    curia::backup::with_backup(&v.backup, |p| {
        use horreum::wire::{DiskStatus, FolderStatus, PersonaStatus, Version};
        let folder = |f: u64| FolderStatus { folder: f, name: Some(format!("Documents {f}")), newest: Some(Version { generation: 3, time_ns: 1_766_400_000_000_000_000 }) };
        let ps = |persona: Option<&str>, adopted, folders: Vec<FolderStatus>| PersonaStatus { persona: persona.map(str::to_string), adopted, folders, error: Some("the disk is full".into()), next_ns: Some(1_766_403_600_000_000_000), restore_pending: false, restorable: Vec::new(), left: Vec::new() };
        p.apply(curia::backup::Got::Status(Ok(vec![
            DiskStatus { disk: "aa".into(), part: "da1".into(), read_only: false, bytes: 1 << 40, free: 1 << 39, passwords: None, personas: vec![ps(None, Some(true), vec![folder(3), folder(4)]), ps(Some("work"), Some(false), Vec::new())] },
            DiskStatus { disk: "bb".into(), part: "da2".into(), read_only: true, bytes: 0, free: 0, passwords: None, personas: vec![ps(Some("work"), Some(true), vec![folder(7)])] },
        ])));
        p.toggle("aa", &None, 3);
        p.apply(curia::backup::Got::Versions(curia::backup::Open { disk: "aa".into(), persona: None, folder: 3 }, Ok(vec![Version { generation: 3, time_ns: 1_766_400_000_000_000_000 }, Version { generation: 2, time_ns: 1_766_300_000_000_000_000 }])));
        p.stop("aa", &None);
        p.take_wants();
    });
    // 8. Printers: 2 printers, one renaming active simultaneously with Add form.
    curia::printers::with_printers(&v.printers, |p| {
        let mk_printer = |id: u32, name: &str, shared: bool| Printer {
            id,
            name: name.into(),
            uri: format!("ipps://10.0.0.{}/ipp/print", 4 + id),
            tls: true,
            fingerprint: None,
            uuid: None,
            make_and_model: "LaserJet".into(),
            location: "2F".into(),
            network: "home".into(),
            elsewhere: false,
            state: None,
            reasons: vec![],
            markers: vec![],
            media_supported: vec![],
            media_default: None,
            duplex: true,
            color: false,
            new: false,
            changed: None,
            persona: String::new(),
            shared,
        };
        p.apply(PrintGot::Printers(Ok(vec![
            mk_printer(1, "Office", false),
            mk_printer(2, "Studio", true),
        ])));
        p.renaming = Some(1);
    });

    // 9. VPN: 2 disconnected tunnels (WireGuard + corporate with personas + Choice/GatewayChoice sign-in + CSR + creating + creating_ac ALL active!).
    curia::vpn::with_vpn(&v.vpn, |p| {
        let mk = |name: &str, kind: VpnKind, scope: Scope| VpnDetails {
            profile: VpnProfile {
                tunnel: Tunnel { name: name.into(), kind, state: VpnState::Down, scope },
                block: true,
                full: true,
            },
            public: "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=".into(),
            endpoint: "203.0.113.5:51820".parse().unwrap(),
            addrs: vec![Net::parse("10.7.0.2/32").unwrap()],
            routes: 1,
            dns: vec![],
            rx: 0,
            tx: 0,
            starts: 0,
            corporate: None,
            error: None,
            banner: None,
        };
        p.apply(VpnGot::Tunnels(Ok(vec![
            mk("home-wg", VpnKind::WireGuard, Scope::Personas),
            mk("corp", VpnKind::AnyConnect, Scope::Personas),
        ])));
        p.apply(VpnGot::Personas(Ok((
            vec!["work".into(), "school".into()],
            vec![("work".into(), "home-wg".into()), ("school".into(), "corp".into())],
        ))));
        p.apply(VpnGot::CertRequest(Ok(("corp".into(), "-----BEGIN CERTIFICATE REQUEST-----\nAAA\n-----END CERTIFICATE REQUEST-----".into()))));
        p.apply(VpnGot::Prompt(
            "corp".into(),
            Ok(Some(Ask::Form(Form {
                title: "Sign in".into(),
                message: "Choose gateway and group".into(),
                banner: String::new(),
                error: String::new(),
                fields: vec![
                    Field {
                        label: "Gateway".into(),
                        kind: FieldKind::GatewayChoice,
                        choices: vec![("us".into(), "US East".into()), ("eu".into(), "EU West".into())],
                    },
                    Field {
                        label: "Group".into(),
                        kind: FieldKind::Choice,
                        choices: vec![("eng".into(), "Engineering".into()), ("ops".into(), "Ops".into())],
                    },
                ],
            }))),
        ));
        p.creating = true;
        p.creating_ac = true;
    });

    // 10. Workspace access.
    curia::workspace_access::update(&v.workspaces, |w| {
        let mk_ws = |name: &str, persona: &str, running: bool| WorkspaceInfo {
            name: name.into(),
            toolchain: "rust".into(),
            persona: persona.into(),
            network: "registries".into(),
            uses: vec![],
            running,
            object_cache: false,
            hosts: vec![],
            hosts_default: true,
            screenshots: false,
        };
        w.apply(Ok(PortResponse::WorkspaceList {
            workspaces: vec![mk_ws("atrium", "work", true), mk_ws("notes", "personal", false)],
            toolchains: vec![],
        }));
    });
}

#[test]
fn rail_icons_are_all_distinct_and_verified_in_phosphor() {
    let mut seen = BTreeSet::new();
    for w in Which::ALL {
        let ic = w.icon();
        assert!(
            seen.insert(ic),
            "Duplicate rail icon U+{:04X} on {:?}",
            ic as u32,
            w
        );
        assert!(
            phosphor::ALL.iter().any(|(_, c)| *c == ic),
            "Rail icon U+{:04X} for {:?} is not in pergola::widgets::phosphor::ALL",
            ic as u32,
            w
        );
    }
    assert_eq!(seen.len(), Which::ALL.len());
}

#[test]
fn header_zero_overlap_and_budgets_at_1280_and_960_light_and_dark() {
    for &(w, h) in &[(1280.0, 720.0), (960.0, 720.0)] {
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (mut app, view, _) = build_app(Which::Network, (w, h));
            populate_all_pages(&view);
            app.set_theme(theme);

            for which in Which::ALL {
                view.which.set(which);
                app.tick();
                let tree = app.tree();
                let label = format!("{which:?} {w}x{h} {:?}", theme.mode);

                assert_header_zero_overlap(tree, theme, w, which.title(), &label);
                assert_atlas_budget(tree, &label);
                assert_no_missing_unicode_ui_glyphs(tree, &label);
                assert_no_accent_fg_fill_misuse(tree, theme, &label);

                let ctas = count_accent_fill_ctas(tree, theme);
                assert!(
                    ctas <= 1,
                    "{label}: expected <= 1 accent_fill CTA, found {ctas}"
                );
                assert!(
                    tree.len() < 600,
                    "{label}: scene op count {} exceeds 600 persistent chrome budget",
                    tree.len()
                );

                // StatusBar sits at bottom [h - STATUS_BAR_H, h) and has 0 accent_fill
                // (ignore off-screen nodes inside clipped ScrollView content).
                let af = theme.accent_fill();
                let mut in_scroll: BTreeSet<u32> = BTreeSet::new();
                for (id, n) in tree.iter() {
                    if matches!(n, Node::Scroll { .. }) {
                        in_scroll.insert(id.0);
                    }
                }
                let is_scrolled_child = |mut id: pergola::NodeId| {
                    while let Some(p) = tree.parent_of(id) {
                        if in_scroll.contains(&p.0) {
                            return true;
                        }
                        id = p;
                    }
                    false
                };
                for (id, n) in tree.iter() {
                    if is_scrolled_child(id) {
                        continue;
                    }
                    if let Node::Rect { rect, fill, .. } = n {
                        if rect.y() >= h - STATUS_BAR_H - 0.5
                            && rect.y() < h
                            && approx_color(*fill, af)
                        {
                            panic!("{label}: accent_fill rect inside StatusBar at {rect:?}");
                        }
                    }
                }
                assert!(
                    texts(tree).iter().any(|s| s == "Ctrl+Shift+P Commands"),
                    "{label}: StatusBar right shortcut hint missing"
                );
            }
        }
    }
}

#[test]
fn display_sound_vpn_network_eliminate_accent_overload_and_raw_symbols() {
    let (mut app, view, _) = build_app(Which::Display, (1280.0, 720.0));
    populate_all_pages(&view);

    // Display at rest: 0 accent_fill (Segmented controls replace Look::Primary choices).
    app.tick();
    assert_eq!(count_accent_fill_ctas(app.tree(), Semantic::LIGHT), 0);

    // Display during resolution trial: exactly 1 accent_fill ("Keep").
    with_disp(&view.disp, |d| {
        d.pick_mode(
            WmDisplayMode { width: 1280, height: 720, refresh_mhz: 60000, preferred: false },
            Instant::now(),
        );
    });
    app.tick();
    assert_eq!(count_accent_fill_ctas(app.tree(), Semantic::LIGHT), 1);

    // Sound with muted master & muted app: 0 accent_fill!
    view.which.set(Which::Sound);
    app.tick();
    assert_eq!(count_accent_fill_ctas(app.tree(), Semantic::LIGHT), 0);

    // Network: no raw "−" / "+" text buttons; uses phosphor::MINUS / phosphor::PLUS.
    view.which.set(Which::Network);
    app.tick();
    let net_texts = texts(app.tree());
    assert!(!net_texts.iter().any(|s| s == "−" || s == "+"), "raw −/+ text buttons must be replaced");
    assert!(net_texts.iter().any(|s| *s == phosphor::MINUS.to_string()));
    assert!(net_texts.iter().any(|s| *s == phosphor::PLUS.to_string()));
    assert!(net_texts.iter().any(|s| s == "Priority 2"));

    // VPN: no literal " \u{2713}" strings; uses phosphor::CHECK icon pills, and <= 1 accent_fill CTA.
    view.which.set(Which::Vpn);
    app.tick();
    let vpn_texts = texts(app.tree());
    assert!(
        !vpn_texts.iter().any(|s| s.contains('\u{2713}')),
        "VPN must use phosphor::CHECK instead of literal U+2713"
    );
    assert!(vpn_texts.iter().any(|s| *s == phosphor::CHECK.to_string()));
    assert!(count_accent_fill_ctas(app.tree(), Semantic::LIGHT) <= 1);

    // Printers: uses phosphor::PRINTER (not FILES) on printer cards, <= 1 accent_fill CTA.
    view.which.set(Which::Printers);
    app.tick();
    let pr_texts = texts(app.tree());
    assert!(pr_texts.iter().any(|s| *s == phosphor::PRINTER.to_string()));
    assert!(!pr_texts.iter().any(|s| *s == phosphor::FILES.to_string()));
    assert!(count_accent_fill_ctas(app.tree(), Semantic::LIGHT) <= 1);
}

#[test]
fn command_palette_dirty_wiring_navigation_and_page_jump() {
    let (mut app, view, dirty) = build_app(Which::Network, (1280.0, 720.0));
    let key = |k: Key, chars: &str, ctrl: bool, shift: bool| Event::Key {
        kind: KeyEventKind::Down,
        key: k,
        modifiers: Modifiers { ctrl, shift, ..Default::default() },
        chars: chars.into(),
    };

    // Clear dirty and verify Ctrl+Shift+P opens palette and marks dirty.
    dirty.store(false, Ordering::SeqCst);
    assert!(view.take_key(&key(Key::Char, "p", true, true)));
    assert!(view.palette.is_open());
    assert!(dirty.load(Ordering::SeqCst), "Opening CommandPalette must set shared dirty flag");

    app.tick();
    assert_atlas_budget(app.tree(), "CommandPalette open");
    assert!(
        texts(app.tree()).iter().any(|s| s.starts_with("Display —")),
        "CommandPalette must list visible settings page entries"
    );

    // Down / Up navigate selection and mark dirty without leaking.
    dirty.store(false, Ordering::SeqCst);
    assert!(view.take_key(&key(Key::Down, "", false, false)));
    assert_eq!(view.palette.selected.get(), 1);
    assert!(dirty.load(Ordering::SeqCst), "Palette Down must mark dirty");

    dirty.store(false, Ordering::SeqCst);
    assert!(view.take_key(&key(Key::Up, "", false, false)));
    assert_eq!(view.palette.selected.get(), 0);
    assert!(dirty.load(Ordering::SeqCst), "Palette Up must mark dirty");

    // Filter for "vpn" and press Enter -> jumps directly to Which::Vpn and closes palette.
    dirty.store(false, Ordering::SeqCst);
    view.palette.query.set(TextEdit::new("vpn"));
    assert!(dirty.load(Ordering::SeqCst), "Palette query edit must mark dirty");
    view.palette.selected.set(0);

    dirty.store(false, Ordering::SeqCst);
    assert!(view.take_key(&key(Key::Enter, "", false, false)));
    assert!(!view.palette.is_open());
    assert_eq!(view.which.get(), Which::Vpn);
    assert!(dirty.load(Ordering::SeqCst), "Palette Enter jump must mark dirty");

    // Re-open and press Esc -> closes cleanly.
    assert!(view.take_key(&key(Key::Char, "p", true, true)));
    assert!(view.palette.is_open());
    dirty.store(false, Ordering::SeqCst);
    assert!(view.take_key(&key(Key::Escape, "", false, false)));
    assert!(!view.palette.is_open());
    assert!(dirty.load(Ordering::SeqCst), "Palette Esc close must mark dirty");

    // Jump to "Network IP & DNS Details" -> switches to Network and opens show_details!
    assert!(view.take_key(&key(Key::Char, "p", true, true)));
    view.palette.query.set(TextEdit::new("ip & dns"));
    view.palette.selected.set(0);
    assert!(view.take_key(&key(Key::Enter, "", false, false)));
    assert_eq!(view.which.get(), Which::Network);
    assert!(view.page.get_cloned().show_details);
}

#[test]
fn status_bar_surfaces_notices_and_limen_embeds_are_preserved() {
    let (mut app, view, _) = build_app(Which::Network, (1280.0, 720.0));

    // Transient Network notice appears in bottom StatusBar, and Limen PICK_SLOT is placed.
    with(&view.page, |p| {
        p.take_wants();
        p.apply(NetGot::Status(Some(NetStatus {
            link: Link::Wifi,
            online: Online::Yes,
            metered: false,
            bars: Some(4),
            ssid: Some(b"home".to_vec()),
            portal: None,
        })));
        p.notice = Some(curia::network::Notice {
            text: "Wrong passphrase for cafe".into(),
            error: true,
        });
        p.pick = Some(curia::network::NetPick::Ca);
    });
    app.tick();
    assert!(
        texts(app.tree()).iter().any(|s| s == "Wrong passphrase for cafe"),
        "Network transient notice must surface in StatusBar"
    );
    let slots = app.take_slot_changes();
    assert!(
        slots.iter().any(|(k, r)| *k == curia::vpn::PICK_SLOT && r.is_some()),
        "Limen PICK_SLOT must be preserved on Network page"
    );

    // Limen app-settings PANE_SLOT (560x420) preserved on Apps page.
    view.which.set(Which::Apps);
    with_apps(&view.apps, |a| {
        a.apply(AppsGot::List(Ok(vec![AccessEntry {
            id: "org.atrium.mail".into(),
            name: "Mail".into(),
            by: Some(AccessBy::You),
            asks: vec![],
            missing: vec![],
            yours: None,
            restricted: vec![],
            settings: true,
            background: None,
            listen: None,
        }])));
        a.open_settings("org.atrium.mail");
    });
    app.tick();
    let slots = app.take_slot_changes();
    let pane_rect = slots
        .iter()
        .find_map(|(k, r)| (*k == curia::apps::PANE_SLOT).then_some(*r))
        .flatten()
        .expect("Limen apps::PANE_SLOT must be placed when app settings pane is open");
    assert!((pane_rect.w() - curia::apps::PANE_W).abs() <= 1.0);
    assert!((pane_rect.h() - curia::apps::PANE_H).abs() <= 1.0);
    assert!(
        pane_rect.y() >= HEADER_BAR_H && pane_rect.y() + pane_rect.h() <= 720.0 - STATUS_BAR_H,
        "App settings pane {pane_rect:?} must stay strictly between HeaderBar and StatusBar"
    );

    // Workspace access credentials view renders cleanly with 0 accent_fill.
    view.which.set(Which::WorkspaceCredentials);
    curia::workspace_access::update(&view.workspaces, |w| {
        w.apply(Ok(PortResponse::WorkspaceList {
            workspaces: vec![WorkspaceInfo {
                name: "atrium".into(),
                toolchain: "rust".into(),
                persona: "work".into(),
                network: "registries".into(),
                uses: vec![],
                running: true,
                object_cache: false,
                hosts: vec![],
                hosts_default: true,
                screenshots: false,
            }],
            toolchains: vec![],
        }));
        w.apply(Ok(PortResponse::WorkspaceCredentials {
            credentials: vec![WorkspaceCredential {
                id: [0xAB; 16],
                kind: WorkspaceCredentialKind::SshKey,
                label: "Work SSH Key".into(),
                granted: true,
            }],
        }));
    });
    app.tick();
    assert_eq!(count_accent_fill_ctas(app.tree(), Semantic::LIGHT), 0);
}

#[test]
fn app_updates_live_patch_states_comply_with_chrome_and_light_dark() {
    use curia::app_updates::{
        ActivePatchInfo, HotswappedKmodInfo, LiveUpdateAction, LiveUpdateState, LiveUpdateStatus,
        Page as UpdatesPage,
    };

    let active_status = LiveUpdateStatus {
        schema_version: 1,
        klp_enabled: true,
        verifier_registered: true,
        require_sig: true,
        klp_active: true,
        active_count: 1,
        min_epoch: 12,
        active_epoch: 12,
        transitions_ok: 5,
        transitions_timeout: 0,
        active_patches: vec![ActivePatchInfo {
            name: "kern-cve-2026-01".into(),
            target: "kernel".into(),
            epoch: 12,
            key_id: "0123456789abcdef0123456789abcdef".into(),
            key_role: "boot".into(),
        }],
        hotswapped_kmods: vec![HotswappedKmodInfo {
            name: "tessera_fs.ko".into(),
            epoch: 11,
            key_id: "fedcba9876543210fedcba9876543210".into(),
            key_role: "boot".into(),
        }],
        reloaded_services: vec!["frescod".into()],
        reboot_required: false,
        reboot_reason: String::new(),
        ab_active_slot: Some("A".into()),
        ab_pending_slot: None,
        ab_last_failed_slot: None,
        ..Default::default()
    };

    let restart_status = LiveUpdateStatus {
        schema_version: 1,
        klp_enabled: true,
        verifier_registered: true,
        require_sig: true,
        klp_active: true,
        active_count: 1,
        min_epoch: 12,
        active_epoch: 12,
        transitions_ok: 5,
        transitions_timeout: 0,
        active_patches: vec![],
        hotswapped_kmods: vec![],
        reloaded_services: vec![],
        reboot_required: true,
        reboot_reason: "Base OS ABI update (struct vnode layout changed) requires a restart.".into(),
        ab_active_slot: Some("A".into()),
        ab_pending_slot: Some("B".into()),
        ab_last_failed_slot: None,
        ..Default::default()
    };

    let ready_status = LiveUpdateStatus {
        schema_version: 1,
        klp_enabled: true,
        verifier_registered: true,
        require_sig: true,
        klp_active: false,
        active_count: 0,
        min_epoch: 12,
        active_epoch: 0,
        transitions_ok: 0,
        transitions_timeout: 0,
        active_patches: vec![],
        hotswapped_kmods: vec![],
        reloaded_services: vec![],
        reboot_required: false,
        reboot_reason: String::new(),
        ab_active_slot: Some("B".into()),
        ab_pending_slot: None,
        ab_last_failed_slot: None,
        ..Default::default()
    };

    let fallback_status = LiveUpdateStatus {
        schema_version: 1,
        klp_enabled: true,
        verifier_registered: true,
        require_sig: true,
        klp_active: false,
        active_count: 0,
        min_epoch: 12,
        active_epoch: 0,
        transitions_ok: 0,
        transitions_timeout: 0,
        active_patches: vec![],
        hotswapped_kmods: vec![],
        reloaded_services: vec![],
        reboot_required: false,
        reboot_reason: String::new(),
        ab_active_slot: Some("A".into()),
        ab_pending_slot: None,
        ab_last_failed_slot: Some("B".into()),
        ..Default::default()
    };

    let cases: &[(&str, LiveUpdateState, usize, &[&str], Option<&str>)] = &[
        (
            "active",
            LiveUpdateState::Ready(active_status),
            0,
            &[
                "Bootless Updates",
                "Live-patched (no reboot needed)",
                "Verified \"boot\" key",
                "Slot A",
                "Epoch 12 (min 12) · 1 active patch · 1 hot-swapped module",
                "Patch kern-cve-2026-01: target kernel · epoch 12 · key 0123456789ab",
                "Module tessera_fs.ko: hot-swapped · epoch 11 · key fedcba987654",
                "Check for live updates",
                "opifex · 1 installed app · Live-patched (epoch 12) · Slot A",
            ],
            Some("Check for live updates"),
        ),
        (
            "restart_required",
            LiveUpdateState::Ready(restart_status),
            0,
            &[
                "Bootless Updates",
                "Restart required",
                "Slot A",
                "Trial B pending reboot",
                "Base OS ABI update (struct vnode layout changed) requires a restart.",
                "Epoch 12 · 1 active live patch · Restart your computer when ready",
                "Restart to complete",
                "opifex · 1 installed app · Restart required · Slot A",
            ],
            Some("Restart to complete"),
        ),
        (
            "ready",
            LiveUpdateState::Ready(ready_status),
            0,
            &[
                "Bootless Updates",
                "Kernel live-patch ready",
                "Verified \"boot\" key",
                "Slot B",
                "Min epoch 12 · verifier active · 0 pending · boot-key verified",
                "Check for live updates",
                "opifex · 1 installed app · Kernel live-patch ready · Slot B",
            ],
            Some("Check for live updates"),
        ),
        (
            "pending_klp",
            LiveUpdateState::Ready(LiveUpdateStatus {
                schema_version: 1,
                klp_enabled: true,
                verifier_registered: true,
                require_sig: true,
                klp_active: false,
                active_count: 0,
                min_epoch: 12,
                ab_active_slot: Some("A".into()),
                ..Default::default()
            }),
            2,
            &[
                "Bootless Updates",
                "Kernel live-patch ready",
                "Slot A",
                "Min epoch 12 · verifier active · 2 pending · boot-key verified",
                "Apply live patch",
            ],
            Some("Apply live patch"),
        ),
        (
            "fallback_slot",
            LiveUpdateState::Ready(fallback_status),
            0,
            &[
                "Bootless Updates",
                "Slot A",
                "Fallback slot active",
                "Check for live updates",
            ],
            Some("Check for live updates"),
        ),
        (
            "unavailable",
            LiveUpdateState::Unavailable,
            0,
            &[
                "Bootless Updates",
                "Unavailable on this host",
                "Live kernel patching is not active on this host.",
            ],
            None,
        ),
        (
            "degraded",
            LiveUpdateState::Degraded("liveupd status snapshot exceeds 16384 bytes".into()),
            0,
            &[
                "Bootless Updates",
                "Status unavailable",
                "liveupd status snapshot exceeds 16384 bytes",
                "Check for live updates",
            ],
            Some("Check for live updates"),
        ),
        (
            "unverified_sig_off",
            LiveUpdateState::Ready(LiveUpdateStatus {
                schema_version: 1,
                klp_enabled: true,
                verifier_registered: true,
                require_sig: false,
                klp_active: true,
                active_count: 1,
                min_epoch: 12,
                active_epoch: 12,
                active_patches: vec![ActivePatchInfo {
                    name: "kern-test".into(),
                    target: "kernel".into(),
                    epoch: 12,
                    key_id: "0123456789ab".into(),
                    key_role: "boot".into(),
                }],
                ..Default::default()
            }),
            0,
            &[
                "Bootless Updates",
                "Live-patched (no reboot needed)",
                "Signature unverified",
            ],
            Some("Check for live updates"),
        ),
        (
            "unverified_mixed_role",
            LiveUpdateState::Ready(LiveUpdateStatus {
                schema_version: 1,
                klp_enabled: true,
                verifier_registered: true,
                require_sig: true,
                klp_active: true,
                active_count: 1,
                min_epoch: 12,
                active_epoch: 12,
                active_patches: vec![ActivePatchInfo {
                    name: "kern-cve".into(),
                    target: "kernel".into(),
                    epoch: 12,
                    key_id: "0123456789ab".into(),
                    key_role: "boot".into(),
                }],
                hotswapped_kmods: vec![HotswappedKmodInfo {
                    name: "atrium-gpu-amd".into(),
                    epoch: 12,
                    key_id: "fedcba987654".into(),
                    key_role: "publisher".into(),
                }],
                ..Default::default()
            }),
            0,
            &[
                "Bootless Updates",
                "Live-patched (no reboot needed)",
                "Signature unverified",
            ],
            Some("Check for live updates"),
        ),
    ];

    for &(w, h) in &[(1280.0, 720.0), (960.0, 720.0), (800.0, 600.0)] {
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            for (case_name, live_state, pending_klp_count, want_texts, want_cta) in cases {
                let (mut app, view, _) = build_app(Which::AppUpdates, (w, h));
                app.set_theme(theme);
                view.updates.set(UpdatesPage {
                    rows: vec![opifex::health::AppStatus {
                        id: "org.atrium.reader".into(),
                        version: "1".into(),
                        publisher: "Atrium".into(),
                        source: "catalog:Atrium".into(),
                        update: Some("2".into()),
                        notes: vec!["Security update available".into()],
                        ..Default::default()
                    }],
                    live_update: Some(live_state.clone()),
                    pending_klp_count: *pending_klp_count,
                    ..Default::default()
                });
                app.tick();
                let tree = app.tree();
                let label = format!("AppUpdates:{case_name} {w}x{h} {:?}", theme.mode);

                assert_header_zero_overlap(tree, theme, w, "App updates", &label);
                assert_atlas_budget(tree, &label);
                assert_no_missing_unicode_ui_glyphs(tree, &label);
                assert_no_accent_fg_fill_misuse(tree, theme, &label);
                let cta_count = count_accent_fill_ctas(tree, theme);
                let expected_ctas = usize::from(want_cta.is_some());
                assert_eq!(
                    cta_count, expected_ctas,
                    "{label}: expected {expected_ctas} accent_fill CTA, got {cta_count}"
                );
                assert!(
                    tree.len() < 600,
                    "{label}: scene op count {} >= 600",
                    tree.len()
                );

                let all_texts = texts(tree);
                for expected in *want_texts {
                    assert!(
                        all_texts.iter().any(|s| s == expected),
                        "{label}: missing {expected:?} in {all_texts:?}"
                    );
                }

                if *case_name == "active" {
                    assert!(
                        all_texts.iter().any(|s| *s == phosphor::SHIELD_CHECK.to_string()),
                        "{label}: missing SHIELD_CHECK icon"
                    );
                    assert!(
                        all_texts.iter().any(|s| *s == phosphor::CHECK_CIRCLE.to_string()),
                        "{label}: missing CHECK_CIRCLE icon"
                    );
                } else if *case_name == "restart_required" {
                    assert!(
                        all_texts.iter().any(|s| *s == phosphor::WARNING.to_string()),
                        "{label}: missing WARNING icon"
                    );
                    assert!(
                        all_texts.iter().any(|s| *s == phosphor::ARROW_CLOCKWISE.to_string()),
                        "{label}: missing ARROW_CLOCKWISE icon"
                    );
                } else if case_name.starts_with("unverified_") {
                    assert!(
                        !all_texts.iter().any(|s| s == "Verified \"boot\" key"),
                        "{label}: must NOT display Verified boot key when unverified"
                    );
                    assert!(
                        all_texts.iter().any(|s| *s == phosphor::SHIELD_WARNING.to_string()),
                        "{label}: missing SHIELD_WARNING icon"
                    );
                }
            }
        }
    }

    // Verify interactive primary CTA clicks across RestartToComplete, ApplyLivePatch, and CheckLiveUpdates.
    for (label, live_state, pending_klp_count, expected_action) in [
        (
            "Restart to complete",
            LiveUpdateState::Ready(LiveUpdateStatus {
                schema_version: 1,
                klp_enabled: true,
                verifier_registered: true,
                require_sig: true,
                reboot_required: true,
                ab_active_slot: Some("A".into()),
                ab_pending_slot: Some("B".into()),
                ..Default::default()
            }),
            0usize,
            LiveUpdateAction::RestartToComplete,
        ),
        (
            "Apply live patch",
            LiveUpdateState::Ready(LiveUpdateStatus {
                schema_version: 1,
                klp_enabled: true,
                verifier_registered: true,
                require_sig: true,
                ab_active_slot: Some("B".into()),
                ..Default::default()
            }),
            1usize,
            LiveUpdateAction::ApplyLivePatch,
        ),
        (
            "Check for live updates",
            LiveUpdateState::Ready(LiveUpdateStatus {
                schema_version: 1,
                klp_enabled: true,
                verifier_registered: true,
                require_sig: true,
                ab_active_slot: Some("A".into()),
                ab_last_failed_slot: Some("B".into()),
                ..Default::default()
            }),
            0usize,
            LiveUpdateAction::CheckLiveUpdates,
        ),
    ] {
        let (mut app, view, _) = build_app(Which::AppUpdates, (1280.0, 720.0));
        view.updates.set(UpdatesPage {
            live_update: Some(live_state),
            pending_klp_count,
            ..Default::default()
        });
        app.tick();
        let btn_rect = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { rect, content, .. } if content == label => Some(*rect),
                _ => None,
            })
            .unwrap_or_else(|| panic!("CTA button {label:?} missing"));
        let at = pergola::geom::Point::new(
            btn_rect.x() + btn_rect.w() * 0.5,
            btn_rect.y() + btn_rect.h() * 0.5,
        );
        app.handle_event(Event::PointerMove { at });
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        let page = view.updates.get_cloned();
        assert_eq!(page.live_action, Some(expected_action));
        assert_eq!(page.status, expected_action.status_message());
    }
}

#[test]
fn power_page_renders_persona_sleep_security_within_single_cta_budget() {
    use curia::power::{with_power, PowerGot, PowerSnapshot};

    for (w, h) in [(1280.0, 720.0), (1920.0, 1080.0)] {
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let label = format!("power-d2 {w}x{h} {theme:?}");
            let (mut app, view, _) = build_app(Which::Power, (w, h));
            with_apps(&view.apps, |a| {
                a.crossings = Some(Ok((
                    vec![
                        ("work".into(), "blue".into()),
                        ("school".into(), "green".into()),
                    ],
                    Vec::new(),
                )));
            });
            with_power(&view.power, |p| {
                p.apply(PowerGot::Status(Ok(PowerSnapshot {
                    on_ac: false,
                    battery_percent: Some(64),
                    lock_personas_on_sleep: vec!["work".into()],
                    ..Default::default()
                })));
            });
            app.tick();
            let tree = app.tree();
            assert_header_zero_overlap(tree, theme, w, "Power", &label);
            assert_atlas_budget(tree, &label);
            assert_no_missing_unicode_ui_glyphs(tree, &label);
            assert_no_accent_fg_fill_misuse(tree, theme, &label);
            assert_eq!(
                count_accent_fill_ctas(tree, theme),
                0,
                "{label}: Power page uses 0 accent_fill CTAs"
            );

            let all_texts = texts(tree);
            for expected in [
                "Persona sleep security",
                "Work",
                "School",
                "Lock on sleep",
                "Keep open",
            ] {
                assert!(
                    all_texts.iter().any(|s| s == expected),
                    "{label}: missing {expected:?} in {all_texts:?}"
                );
            }
        }
    }
}
