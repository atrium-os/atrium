//! Validation rules per `docs/spec/portcullis.md` §3.3.
//!
//! Returns a structured `Report` so callers can render errors and
//! warnings differently. Errors block use of the manifest;
//! warnings (e.g. unknown capability keys) are advisory.

use crate::schema::{Capabilities, Manifest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub errors:   Vec<String>,
    pub warnings: Vec<String>,
}

impl Report {
    pub fn is_ok(&self) -> bool { self.errors.is_empty() }
}

pub fn validate(m: &Manifest) -> Report {
    let mut r = Report { errors: vec![], warnings: vec![] };

    let mut runtimes = std::collections::BTreeSet::new();
    if m.shared_runtimes.len() > 16 { r.errors.push("at most 16 shared runtimes per app".into()); }
    let hex = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    for dep in &m.shared_runtimes {
        if !is_valid_app_id(&dep.id) || dep.id.len() > 128 || !runtimes.insert(&dep.id)
            || !(dep.catalog == "atrium" || dep.catalog.strip_prefix("sha256:").is_some_and(|s| hex(s, 64)))
            || !(dep.publisher == "platform" && dep.catalog == "atrium" || dep.publisher.strip_prefix("pub:").is_some_and(|s| hex(s, 16)))
            || !runtime_token(&dep.abi) || dep.pin.as_ref().is_some_and(|s| !hex(s, 64)) {
            r.errors.push("invalid or duplicate shared runtime delegation".into());
        }
    }

    /* ── [app] ──────────────────────────────────────────────── */

    if !is_valid_app_id(&m.app.id) {
        r.errors.push(format!(
            "[app].id {:?}: must match `^[a-z][a-z0-9.-]*$` (reverse-DNS style)",
            m.app.id));
    }
    if m.app.name.trim().is_empty() {
        r.errors.push("[app].name: must be non-empty".into());
    }
    if m.app.version.trim().is_empty() {
        r.errors.push("[app].version: must be non-empty".into());
    }
    if let Some(u) = &m.app.updates {
        if !crate::schema::UPDATE_CLASSES.contains(&u.as_str()) {
            r.errors.push(format!("[app].updates {u:?}: one of \"auto\", \"notify\", \"required\""));
        }
    }
    if let Some(cat) = &m.app.category {
        if !crate::schema::APP_CATEGORIES.contains(&cat.as_str()) {
            r.errors.push(format!(
                "[app].category {cat:?}: must be one of {:?}",
                crate::schema::APP_CATEGORIES
            ));
        }
    }
    if let Some(perf) = &m.performance {
        match &perf.profile {
            None => r.errors.push("[performance].profile: must be set when [performance] is present".into()),
            Some(p) if !crate::schema::PERFORMANCE_PROFILES.contains(&p.as_str()) => {
                r.errors.push(format!(
                    "[performance].profile {p:?}: must be one of {:?}",
                    crate::schema::PERFORMANCE_PROFILES
                ));
            }
            Some(_) => {}
        }
    }
    /* entry: relative path within the tree (no leading /, no ..) */
    let e = &m.app.entry;
    if e.starts_with('/') {
        r.errors.push(format!(
            "[app].entry {:?}: must be a relative path within the app tree",
            e));
    }
    if e.split('/').any(|c| c == "..") {
        r.errors.push(format!(
            "[app].entry {:?}: must not contain `..` path components", e));
    }
    if e.trim().is_empty() {
        r.errors.push("[app].entry: must be non-empty".into());
    } else if !is_safe_entry(e) {
        r.errors.push(format!("[app].entry {e:?}: {ENTRY_RULE}"));
    }
    /* [app].commands: separate programs under bin/, each named once. */
    if m.app.commands.len() > crate::schema::MAX_COMMANDS {
        r.errors.push(format!("[app].commands: at most {}", crate::schema::MAX_COMMANDS));
    }
    let mut seen = std::collections::BTreeSet::new();
    for c in &m.app.commands {
        if !c.strip_prefix("bin/").is_some_and(|n| !n.contains('/')) || !is_safe_entry(c) {
            r.errors.push(format!("[app].commands {c:?}: `bin/` and a program's name ({ENTRY_RULE})"));
        } else if c == e {
            r.errors.push(format!("[app].commands {c:?}: is the app's own entry"));
        } else if !seen.insert(c.as_str()) {
            r.errors.push(format!("[app].commands {c:?}: named twice"));
        }
    }
    /* [bundle].entry overrides [app].entry (Manifest::entry) and becomes the
     * jail's exec.start, so it gets every check [app].entry gets. */
    if let Some(be) = m.bundle.as_ref().and_then(|b| b.entry.as_deref()) {
        if !is_safe_entry(be) {
            r.errors.push(format!("[bundle].entry {be:?}: {ENTRY_RULE}"));
        }
    }

    if let Some(b) = &m.bundle {
        for p in &b.extra_libs {
            if !crate::schema::valid_extra_lib(p) {
                r.errors.push(format!("[bundle] extra-libs {p:?}: a library's file name (`*` and `?` allowed), not a path"));
            }
        }
    }

    /* ── [capabilities] ─────────────────────────────────────── */

    validate_capabilities(&m.capabilities, "[capabilities]", &mut r);

    /* ── [[workers]], [roles], [ipc] (app-composition.md §4.1, §5.1) ── */

    let mut names = std::collections::BTreeSet::new();
    for (i, w) in m.workers.iter().enumerate() {
        let ctx = format!("[[workers]] #{} ({:?})", i + 1, w.name);
        if w.name.is_empty() || w.name.len() > 32
            || !w.name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || w.name.starts_with('-') {
            r.errors.push(format!("{ctx}.name: 1 to 32 of `a-z 0-9 -`, not starting with `-`"));
        }
        if !names.insert(w.name.as_str()) {
            r.errors.push(format!("{ctx}.name: two workers are called {:?}", w.name));
        }
        let e = &w.entry;
        if e.trim().is_empty() || e.starts_with('/') || e.split('/').any(|c| c == "..") {
            r.errors.push(format!("{ctx}.entry {e:?}: a relative path in the bundle, without `..`"));
        } else if !is_safe_entry(e) {
            r.errors.push(format!("{ctx}.entry {e:?}: {ENTRY_RULE}"));
        }
        if e == &m.app.entry {
            r.errors.push(format!("{ctx}.entry {e:?}: is the app's own entry; a worker is a separate program"));
        }
        if let Some(mem) = &w.memory {
            if !is_valid_size(mem) {
                r.errors.push(format!("{ctx}.memory {mem:?}: must look like \"512M\", \"2G\""));
            }
        }
        if let Some(t) = &w.cpu {
            if !is_valid_duration(t) {
                r.errors.push(format!("{ctx}.cpu {t:?}: must look like \"10s\", \"2m\""));
            }
        }
    }
    if m.workers.len() > 16 {
        r.errors.push(format!("[[workers]]: {} declared, at most 16", m.workers.len()));
    }
    let role_name = |n: &str| !n.is_empty() && n.len() <= 32
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if let Some(roles) = &m.roles {
        for n in roles.implements.iter().filter(|n| !role_name(n)) {
            r.errors.push(format!("[roles].implements {n:?}: a role name, `a-z 0-9 -`"));
        }
        if let Some(st) = &roles.share_target {
            if !roles.implements.iter().any(|n| n == "share-target") {
                r.errors.push("[roles.share-target] without \"share-target\" in [roles].implements".into());
            }
            if st.mime.is_empty() || st.mime.len() > 32 {
                r.errors.push(format!("[roles.share-target].mime: {} types, 1 to 32", st.mime.len()));
            }
            for t in st.mime.iter().filter(|t| !is_mime_pattern(t)) {
                r.errors.push(format!("[roles.share-target].mime {t:?}: a media type (`text/plain`), a family (`image/*`) or `*/*`"));
            }
        }
        let plugin = roles.implements.iter().any(|n| n == "editor-extension");
        match &roles.editor_extension {
            None if plugin => r.errors.push("\"editor-extension\" in [roles].implements without [roles.editor-extension]".into()),
            None => {}
            Some(_) if !plugin => r.errors.push("[roles.editor-extension] without \"editor-extension\" in [roles].implements".into()),
            Some(x) => {
                let id = |s: &str| !s.is_empty() && s.len() <= 64
                    && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'));
                if x.languages.is_empty() || x.languages.len() > 16 {
                    r.errors.push(format!("[roles.editor-extension].languages: {} names, 1 to 16", x.languages.len()));
                }
                for l in x.languages.iter().filter(|l| *l != "*" && !id(l)) {
                    r.errors.push(format!("[roles.editor-extension].languages {l:?}: a language name, `a-z 0-9 . - _`, or `*`"));
                }
                if x.commands.len() > 64 {
                    r.errors.push(format!("[roles.editor-extension].commands: {}, at most 64", x.commands.len()));
                }
                for c in x.commands.iter().filter(|c| !id(c)) {
                    r.errors.push(format!("[roles.editor-extension].commands {c:?}: `a-z 0-9 . - _`, at most 64 bytes"));
                }
                if let Some(t) = &x.panel {
                    if t.trim().is_empty() || t.len() > 80 || t.chars().any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
                        r.errors.push(format!("[roles.editor-extension].panel {t:?}: a title of 1 to 80 bytes, one line"));
                    }
                }
            }
        }
        /* The pinned roles' program: a separate program in the bundle. */
        if let Some(p) = &roles.pinned {
            let e = &p.entry;
            if e.trim().is_empty() || e.starts_with('/') || e.split('/').any(|c| c == "..") {
                r.errors.push(format!("[roles.pinned].entry {e:?}: a relative path in the bundle, without `..`"));
            } else if !is_safe_entry(e) {
                r.errors.push(format!("[roles.pinned].entry {e:?}: {ENTRY_RULE}"));
            }
            if e == &m.app.entry {
                r.errors.push(format!("[roles.pinned].entry {e:?}: is the app's own entry; the provider is a separate program"));
            }
        }
        let pane = roles.implements.iter().any(|n| n == "app-settings");
        match &roles.app_settings {
            None if pane => r.errors.push("\"app-settings\" in [roles].implements without [roles.app-settings]".into()),
            None => {}
            Some(_) if !pane => r.errors.push("[roles.app-settings] without \"app-settings\" in [roles].implements".into()),
            Some(s) => {
                let e = &s.entry;
                if e.trim().is_empty() || e.starts_with('/') || e.split('/').any(|c| c == "..") {
                    r.errors.push(format!("[roles.app-settings].entry {e:?}: a relative path in the bundle, without `..`"));
                } else if !is_safe_entry(e) {
                    r.errors.push(format!("[roles.app-settings].entry {e:?}: {ENTRY_RULE}"));
                }
                if e == &m.app.entry {
                    r.errors.push(format!("[roles.app-settings].entry {e:?}: is the app's own entry; the pane is a separate program"));
                }
                if !crate::schema::pane_data_ok(&s.data) {
                    r.errors.push(format!("[roles.app-settings].data {:?}: a relative folder of 1 to 8 plain names, not under dev/ or atrium/", s.data));
                }
            }
        }
    }
    if let Some(ipc) = &m.ipc {
        for (k, list) in [("provides", &ipc.provides), ("uses", &ipc.uses)] {
            for n in list {
                let ok = n.split_once('/').is_some_and(|(id, v)| is_valid_app_id(id) && !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
                if !ok {
                    r.errors.push(format!("[ipc].{k} {n:?}: a service name and a version, `com.example.app.service/1`"));
                }
            }
        }
        // A service is named under the app's own id.
        for n in &ipc.provides {
            let id = n.split('/').next().unwrap_or("");
            if id != m.app.id && !id.starts_with(&format!("{}.", m.app.id)) {
                r.errors.push(format!("[ipc].provides {n:?}: must be under the app's own id {:?}", m.app.id));
            }
        }
    }

    /* ── [setup] + [setup.capabilities] ─────────────────────── */

    if let Some(setup) = &m.setup {
        if setup.command.trim().is_empty() {
            r.errors.push("[setup].command: must be non-empty".into());
        }
        if let Some(t) = &setup.timeout {
            if !is_valid_duration(t) {
                r.errors.push(format!(
                    "[setup].timeout {:?}: must look like \"120s\", \"5m\", or \"1h\"",
                    t));
            }
        }
        if let Some(caps) = &setup.capabilities {
            validate_capabilities(caps, "[setup.capabilities]", &mut r);
        }
    }

    /* ── [resources] ────────────────────────────────────────── */

    if let Some(res) = &m.resources {
        if let Some(mem) = &res.memory {
            if !is_valid_size(mem) {
                r.errors.push(format!(
                    "[resources].memory {:?}: must look like \"512M\", \"2G\"", mem));
            }
        }
        if let Some(pool) = &res.pool {
            if !(pool.weight.is_finite() && pool.weight > 0.0) {
                r.errors.push(format!("[resources.pool].weight {}: must be > 0", pool.weight));
            }
            if let Some(f) = &pool.floor {
                if !is_valid_size(f) {
                    r.errors.push(format!(
                        "[resources.pool].floor {:?}: must look like \"256M\", \"1G\"", f));
                }
            }
        }
        if let Some(cpu) = res.cpu {
            if cpu == 0 {
                r.errors.push("[resources].cpu: 0 is invalid (use absent or ≥ 1)".into());
            }
        }
    }

    /* ── [background.resident] (background-apps.md §3.1, G3) ── */

    /* A background app must name its ceilings, so none runs without limits. */
    if m.resident().is_some() {
        let res = m.resources.as_ref();
        if res.and_then(|r| r.memory.as_ref()).is_none() || res.and_then(|r| r.cpu).is_none() {
            r.errors.push("[background.resident] needs [resources] memory and cpu: \
                           a background app must name its limits".into());
        }
    }
    if !m.listen().is_empty() && m.resources.is_none() {
        r.warnings.push("network.listen with no [resources]: a server that the network can \
                         reach should name its limits".into());
    }

    /* ── [[opens]] (opening-files.md §5.1) ───────────────────── */

    let mut seen = std::collections::BTreeSet::new();
    for o in &m.opens {
        if o.types.is_empty() {
            r.errors.push("[[opens]].types: must name at least one type".into());
        }
        for t in &o.types {
            match atrium_types::by_mime(t) {
                None if t.ends_with("/*") => r.errors.push(format!(
                    "[[opens]] {t:?}: no wildcards; name each type")),
                None => r.errors.push(format!(
                    "[[opens]] {t:?}: not a type Atrium knows (atrium-types)")),
                Some(k) if !k.family.declarable() => r.errors.push(format!(
                    "[[opens]] {t:?}: {} files are never opened in an app", k.family.words().to_lowercase())),
                Some(_) => {}
            }
            if !seen.insert(t.as_str()) {
                r.errors.push(format!("[[opens]] {t:?}: listed twice"));
            }
        }
    }
    if seen.len() > crate::schema::MAX_OPENS {
        r.errors.push(format!("[[opens]]: {} types, at most {}", seen.len(), crate::schema::MAX_OPENS));
    }

    /* ── [[links]] (opening-links.md §4.1) ───────────────────── */

    let mut schemes = std::collections::BTreeSet::new();
    for l in &m.links {
        if l.schemes.is_empty() {
            r.errors.push("[[links]].schemes: must name at least one scheme".into());
        }
        for s in &l.schemes {
            if let Err(why) = atrium_links::declarable(s) {
                r.errors.push(format!("[[links]] {why}"));
            } else if atrium_links::WEB.contains(&s.as_str()) && m.capabilities.navigator_broker != Some(true) {
                r.errors.push(format!("[[links]] {s:?}: web links are the Navigator's alone"));
            }
            if !schemes.insert(s.as_str()) {
                r.errors.push(format!("[[links]] {s:?}: listed twice"));
            }
        }
    }
    if schemes.len() > atrium_links::MAX_SCHEMES {
        r.errors.push(format!("[[links]]: {} schemes, at most {}", schemes.len(), atrium_links::MAX_SCHEMES));
    }

    /* ── [supervision] — schema enforces enum values, nothing else here ── */

    r
}

fn validate_capabilities(c: &Capabilities, ctx: &str, r: &mut Report) {
    /* decoders: the system's decoders, by name (app-composition.md C6). */
    if let Some(d) = &c.decoders {
        for n in d {
            if n.is_empty() || n.len() > 32 || !n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                r.errors.push(format!("{ctx}.decoders {n:?}: a decoder name, `a-z 0-9 -`"));
            }
        }
    }
    /* embeds: Limen role names (app-composition.md §3, C7). */
    if let Some(e) = &c.embeds {
        for n in e {
            if n.is_empty() || n.len() > 32 || !n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                r.errors.push(format!("{ctx}.embeds {n:?}: a role name, `a-z 0-9 -`"));
            }
        }
    }
    /* The jail builder accepts only the named graphics profiles. */
    if let Some(g) = &c.graphics {
        if !matches!(g.as_str(), "fresco-socket" | "vulkan-socket" | "fresco" | "vulkan") {
            r.warnings.push(format!(
                "{ctx}.graphics = {g:?}: expected \"fresco-socket\", \"vulkan-socket\", \"fresco\" or \"vulkan\""));
        }
    }

    /* filesystem paths: must be absolute (or `~/`), plain path components
     * without traversal/control/injection chars, and not under reserved prefixes. */
    if let Some(paths) = &c.filesystem {
        for p in paths {
            let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix('/')) else {
                r.errors.push(format!(
                    "{ctx}.filesystem: path {p:?} must be absolute or start with `~/`"));
                continue;
            };
            if !is_safe_capability_path(rest) {
                r.errors.push(format!(
                    "{ctx}.filesystem: path {p:?} must be a plain path without `.`, `..`, whitespace, or control/injection characters"));
            }
            if let Some(reserved) = has_reserved_prefix(p) {
                r.errors.push(format!(
                    "{ctx}.filesystem: path {p:?} starts with reserved prefix {reserved}"));
            }
        }
    }

    /* fonts: only mode = "read-only" recognised today. */
    if let Some(f) = &c.fonts {
        if f.mode != "read-only" {
            r.warnings.push(format!(
                "{ctx}.fonts.mode = {:?}: only \"read-only\" is recognised today",
                f.mode));
        }
        for p in &f.paths {
            let Some(rest) = p.strip_prefix('/') else {
                r.errors.push(format!(
                    "{ctx}.fonts.paths: path {p:?} must be absolute"));
                continue;
            };
            if !is_safe_capability_path(rest) {
                r.errors.push(format!(
                    "{ctx}.fonts.paths: path {p:?} must be a plain path without `.`, `..`, whitespace, or control/injection characters"));
            }
            if let Some(reserved) = has_reserved_prefix(p) {
                r.errors.push(format!(
                    "{ctx}.fonts.paths: path {p:?} starts with reserved prefix {reserved}"));
            }
        }
    }

    if let Some(class) = &c.syscalls {
        if class.is_empty() || !class.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') {
            r.errors.push(format!(
                "{ctx}.syscalls = {class:?}: a profile name is lowercase letters, digits, '-' and '_'"));
        } else if !["renderer", "shader-compiler", "app", "networked", "terminal", "windows", "windows-spawn"].contains(&class.as_str()) {
            r.warnings.push(format!(
                "{ctx}.syscalls = {class:?}: not one of the shipped classes \
                 (renderer, shader-compiler, app, networked, terminal, windows, windows-spawn); the launch \
                 fails unless jaild's policy defines it"));
        }
        if class == "windows-spawn" {
            r.warnings.push(format!(
                "{ctx}.syscalls = \"windows-spawn\": starts other programs from its own \
                 folder; requires explicit approval"));
        }
        if class == "develop" {
            r.errors.push(format!(
                "{ctx}.syscalls = \"develop\": portcullisd gives this class to workspaces \
                 only (ptrace, ktrace); an app can't ask for it"));
        }
        if class == "gpu-executor" {
            r.warnings.push(format!(
                "{ctx}.syscalls = \"gpu-executor\": restricted (starts programs from its \
                 bundle); the GPU executor's class, granted by the system policy only"));
        }
        if class == "gpu-client" || class == "gpu-device-executor" {
            r.warnings.push(format!(
                "{ctx}.syscalls = {class:?}: restricted (GPU driver calls on any buffer or queue \
                 descriptor it holds); the device executor's class, granted by the system policy only"));
        }
        if class == "terminal" {
            r.warnings.push(format!(
                "{ctx}.syscalls = \"terminal\": restricted (runs programs, controls \
                 terminals); requires explicit approval"));
        }
    }

    /* Restricted capabilities: warn so users notice. Policy
     * enforcement (deny unless explicitly granted by admin) lives
     * in portcullisd, not the parser. */
    if c.tessera_cas_read == Some(true) {
        r.warnings.push(format!(
            "{ctx}.tessera-cas-read = true: restricted to system services; \
             requires explicit policy approval"));
    }
    if c.usb_hid == Some(true) {
        r.warnings.push(format!(
            "{ctx}.usb-hid = true: typically restricted to input services; \
             requires explicit policy approval"));
    }
    if c.audio_control == Some(true) {
        r.warnings.push(format!(
            "{ctx}.audio-control = true: restricted to the volume UI (Forum, Curia); \
             requires explicit policy approval"));
    }
    if c.audio_device == Some(true) {
        r.warnings.push(format!(
            "{ctx}.audio-device = true: restricted to output device drivers \
             (vinculum-audio); requires explicit policy approval"));
    }
    if c.removable_media == Some(true) {
        r.warnings.push(format!(
            "{ctx}.removable-media = true: restricted to Forum's bar (USB sticks and eject); \
             requires explicit policy approval"));
    }
    if c.session_lock == Some(true) {
        r.warnings.push(format!(
            "{ctx}.session-lock = true: restricted to Forum's bar (the Lock button); \
             requires explicit policy approval"));
    }
    if c.device_list == Some(true) {
        r.warnings.push(format!(
            "{ctx}.device-list = true: restricted to Curia's Devices page (every device \
             and its hardware ids); requires explicit policy approval"));
    }
    if c.display_settings == Some(true) {
        r.warnings.push(format!(
            "{ctx}.display-settings = true: restricted to the settings app (changes the \
             monitors, the system text size and light/dark); requires explicit policy approval"));
    }
    if c.network_configure == Some(true) {
        r.warnings.push(format!(
            "{ctx}.network-configure = true: restricted to the settings app (changes how \
             the machine is set up on the network); requires explicit policy approval"));
    }
    if c.vpn_configure == Some(true) {
        r.warnings.push(format!(
            "{ctx}.vpn-configure = true: restricted to the settings app (adds, changes \
             and removes VPN tunnels); requires explicit policy approval"));
    }
    if c.network_portal == Some(true) {
        r.warnings.push(format!(
            "{ctx}.network-portal = true: restricted to the Navigator (a sign-in window \
             for a captive portal, on the network's own DNS); requires explicit policy approval"));
    }
    if c.navigator_page == Some(true) {
        r.warnings.push(format!(
            "{ctx}.navigator-page = true: restricted to the Navigator's page child (redeems \
             page tickets at navigatord); requires explicit policy approval"));
    }
    if c.alarm_surface == Some(true) {
        r.warnings.push(format!(
            "{ctx}.alarm-surface = true: restricted to the lock screen (shows ringing alarms \
             and answers them while the seat is locked); requires explicit policy approval"));
    }
    if c.notification_shelf == Some(true) {
        r.warnings.push(format!(
            "{ctx}.notification-shelf = true: restricted to Forum's notification shelf (frescod's \
             activation socket, to grant a press on a toast's action to its app); requires \
             explicit policy approval"));
    }
    if c.navigator_broker == Some(true) {
        r.warnings.push(format!(
            "{ctx}.navigator-broker = true: restricted to the Navigator (its broker's sockets, \
             frescod's chrome and activation sockets, limend, portcullisd and Arca); requires \
             explicit policy approval"));
    }
    if c.removable_files == Some(true) {
        r.warnings.push(format!(
            "{ctx}.removable-files = true: restricted to the file manager (every USB stick, \
             read-write, while it runs); requires explicit policy approval"));
    }
    if c.home_files == Some(true) {
        r.warnings.push(format!(
            "{ctx}.home-files = true: restricted to the file manager (every one of the person's \
             own files, read-write, while it runs); requires explicit policy approval"));
    }
    if c.consoles == Some(true) {
        r.warnings.push(format!(
            "{ctx}.consoles = true: restricted to the system terminal (shells in apps' jails \
             it already shows); requires explicit policy approval"));
    }
    if c.file_picker == Some(true) {
        r.warnings.push(format!(
            "{ctx}.file-picker = true: restricted to the system file picker (puts what the \
             user picks into other apps' jails); requires explicit policy approval"));
    }
    if c.bluetooth_control == Some(true) {
        r.warnings.push(format!(
            "{ctx}.bluetooth-control = true: restricted to the settings app and Forum's bar \
             (pairs and forgets Bluetooth devices); requires explicit policy approval"));
    }
    if c.workspaces == Some(true) {
        r.warnings.push(format!(
            "{ctx}.workspaces = true: restricted to the Workspaces app (makes, changes and \
             deletes the person's workspaces, and opens their terminals); requires explicit policy approval"));
    }
    if c.printers_configure == Some(true) {
        r.warnings.push(format!(
            "{ctx}.printers-configure = true: restricted to the settings app (adds, shares \
             and removes the person's printers, sees their print history); requires explicit policy approval"));
    }
    if c.backups == Some(true) {
        r.warnings.push(format!(
            "{ctx}.backups = true: restricted to Settings and Files (deletes and restores \
             versions of the person's backups, chooses which persona goes to a backup disk); \
             requires explicit policy approval"));
    }
    if c.app_usage == Some(true) {
        r.warnings.push(format!(
            "{ctx}.app-usage = true: restricted to System Monitor (sees what every app of the \
             person's uses, and quits one); requires explicit policy approval"));
    }
    if c.app_grants == Some(true) {
        r.warnings.push(format!(
            "{ctx}.app-grants = true: restricted to the settings app (sees and changes \
             what every app may do); requires explicit policy approval"));
    }
    if c.media_control == Some(true) {
        r.warnings.push(format!(
            "{ctx}.media-control = true: restricted to now-playing and the media keys \
             (Forum, the lock screen); requires explicit policy approval"));
    }
    if let Some(i) = &c.input {
        if c.graphics.is_none() {
            r.warnings.push(format!(
                "{ctx}.input: frescod only delivers input to windows; \
                 without `graphics` it has no effect"));
        }
        if i.raw_hid == Some(true) {
            r.warnings.push(format!(
                "{ctx}.input.raw_hid = true: restricted to specialty hardware \
                 apps; requires explicit policy approval"));
        }
        if i.system_keys == Some(true) {
            r.warnings.push(format!(
                "{ctx}.input.system_keys = true: never granted to apps; the \
                 window manager receives system keys through window-management"));
        }
    }
    if c.camera == Some(true) {
        r.warnings.push(format!(
            "{ctx}.camera = true: requires user prompt; document the use case"));
    }
    if c.microphone == Some(true) {
        r.warnings.push(format!(
            "{ctx}.microphone = true: requires user prompt; document the use case"));
    }

    /* Unknown / future keys: warn (forward compat). */
    for (k, _) in &c.extra {
        r.warnings.push(format!(
            "{ctx}: unknown key {k:?} (forward-compat warning; will be ignored)"));
    }
}

/// `^[a-z][a-z0-9.-]*$` without pulling in regex.
const ENTRY_RULE: &str =
    "a relative path of `A-Z a-z 0-9 . _ + -` components separated by `/`, no `.` or `..` component";

/// An entry path becomes a jail's `exec.start` (portcullis-jail renders it
/// into jail.conf and jail(8) splits it into argv), so it is a plain path and
/// nothing else: no quotes, `$`, `\`, spaces or control characters, which
/// would let a manifest add jail.conf parameters (an `exec.prestart` runs on
/// the host as root) or extra arguments.
pub fn is_safe_entry(e: &str) -> bool {
    !e.is_empty() && e.len() <= 1024 && e.split('/').all(|c| {
        !c.is_empty() && c != "." && c != ".."
            && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    })
}

/// Validates the relative remainder after `/` or `~/` in capability paths so
/// fstab/jail.conf/mount consumers never see traversal, empty segments,
/// whitespace, or control/injection characters.
fn is_safe_capability_path(rest: &str) -> bool {
    !rest.is_empty()
        && rest.len() <= 1024
        && rest.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes().all(|b| {
                    b > 0x20 && b < 0x7f && !matches!(b, b'"' | b'\'' | b'\\' | b'$' | b';')
                })
        })
}

fn has_reserved_prefix(p: &str) -> Option<&'static str> {
    ["/atrium", "/dev", "/var/lib/tessera"]
        .into_iter()
        .find(|&prefix| p.strip_prefix(prefix).is_some_and(|r| r.is_empty() || r.starts_with('/')))
}

/// Whether an app ID uses the installed manifest's identifier syntax.
pub fn runtime_token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

pub fn is_valid_app_id(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    if !first.is_ascii_lowercase() { return false; }
    for c in chars {
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-') {
            return false;
        }
    }
    /* Reject trailing or doubled separators that pkg-id-style names
     * conventionally avoid. */
    if s.ends_with('.') || s.ends_with('-') { return false; }
    if s.contains("..") || s.contains("--") { return false; }
    true
}

/// "120s", "5m", "1h", "30m". Integer + unit, where unit is s/m/h.
fn is_valid_duration(s: &str) -> bool {
    let Some(num) = s.strip_suffix(['s', 'm', 'h']) else { return false };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) && num.parse::<u64>().is_ok_and(|n| n > 0)
}

/// "512M", "2G", "16K". Integer + unit K/M/G.
fn is_valid_size(s: &str) -> bool {
    let Some(num) = s.strip_suffix(['K', 'M', 'G']) else { return false };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) && num.parse::<u64>().is_ok_and(|n| n > 0)
}

#[cfg(test)]
mod composition_tests {
    use crate::Manifest;

    const PHOTOS: &str = r#"
[app]
id = "com.example.photos"
name = "Photos"
version = "1"
entry = "bin/photos"

[capabilities]
graphics = "fresco"
embeds = ["picker", "doc-viewer"]
arca = true

[[workers]]
name   = "decode"
entry  = "bin/photos-decode"
input  = "fd"
lifetime = "call"
memory = "512M"
cpu    = "10s"

[[workers]]
name   = "index"
entry  = "bin/photos-index"
input  = "message"
lifetime = "session"
isolation = "capsicum"

[roles]
implements = ["share-target"]

[ipc]
provides = ["com.example.photos.library/1"]
uses     = ["org.atrium.notify/1"]
"#;

    #[test]
    fn app_commands_are_programs_under_bin() {
        let with = |c: &str| PHOTOS.replace("entry = \"bin/photos\"", &format!("entry = \"bin/photos\"\ncommands = [{c}]"));
        let m = Manifest::from_str(&with("\"bin/photos-cli\", \"bin/p2\"")).unwrap();
        assert!(crate::validate(&m).is_ok(), "{:?}", crate::validate(&m));
        assert_eq!(m.app.commands, ["bin/photos-cli", "bin/p2"]);
        for bad in ["\"photos-cli\"", "\"bin/a/b\"", "\"bin/../x\"", "\"bin/a b\"", "\"bin/photos\"", "\"bin/x\", \"bin/x\"", "\"/bin/x\""] {
            assert!(!crate::validate(&Manifest::from_str(&with(bad)).unwrap()).is_ok(), "{bad}");
        }
        let many: Vec<String> = (0..17).map(|i| format!("\"bin/c{i}\"")).collect();
        assert!(!crate::validate(&Manifest::from_str(&with(&many.join(", "))).unwrap()).is_ok(), "17 commands");
        assert!(Manifest::from_str(PHOTOS).unwrap().app.commands.is_empty(), "none by default");
    }

    #[test]
    fn editor_extension_section() {
        let with = |sec: &str| PHOTOS.replace("implements = [\"share-target\"]", &format!("implements = [\"editor-extension\"]\n\n[roles.editor-extension]\n{sec}"));
        let m = Manifest::from_str(&with("languages = [\"rust\", \"c\"]\ncommands = [\"todo-lens.list\"]\npanel = \"TODOs\"\nworkspace-read = true")).unwrap();
        assert!(crate::validate(&m).is_ok(), "{:?}", crate::validate(&m));
        let x = m.roles.as_ref().unwrap().editor_extension.as_ref().unwrap();
        assert!(x.workspace_read);
        assert_eq!(x.panel.as_deref(), Some("TODOs"));
        assert!(crate::validate(&Manifest::from_str(&with("languages = [\"*\"]")).unwrap()).is_ok());
        for bad in ["languages = []", "languages = [\"Rust\"]", "languages = [\"c\"]\ncommands = [\"a/b\"]", "languages = [\"c\"]\npanel = \"\"", "languages = [\"c\"]\npanel = \"two\\nlines\""] {
            let m = Manifest::from_str(&with(bad)).unwrap();
            assert!(!crate::validate(&m).is_ok(), "{bad}");
        }
        let bare = PHOTOS.replace("implements = [\"share-target\"]", "implements = [\"editor-extension\"]");
        assert!(!crate::validate(&Manifest::from_str(&bare).unwrap()).is_ok(), "the role without the section");
        assert!(Manifest::from_str(&with("languages = [\"c\"]\nnetwork = []")).is_err(), "an unknown key");
    }

    #[test]
    fn share_target_types() {
        let with = |mime: &str| PHOTOS.replace("implements = [\"share-target\"]", &format!("implements = [\"share-target\"]\n\n[roles.share-target]\nmime = {mime}"));
        let m = Manifest::from_str(&with(r#"["text/plain", "image/*", "application/vnd.oasis.opendocument.text"]"#)).unwrap();
        assert!(crate::validate(&m).is_ok());
        assert_eq!(m.roles.as_ref().unwrap().share_target.as_ref().unwrap().mime.len(), 3);
        for bad in [r#"[]"#, r#"["Text/Plain"]"#, r#"["text"]"#, r#"["*/plain"]"#, r#"["text/pl ain"]"#, r#"["image/**"]"#] {
            let m = Manifest::from_str(&with(bad)).unwrap();
            assert!(!crate::validate(&m).is_ok(), "{bad}");
        }
        let without = PHOTOS.replace("implements = [\"share-target\"]", "implements = []\n\n[roles.share-target]\nmime = [\"text/plain\"]");
        assert!(!crate::validate(&Manifest::from_str(&without).unwrap()).is_ok(), "the section without the role");
        assert!(Manifest::from_str(&with(r#"["text/plain"]\ntypes = 1"#)).is_err(), "an unknown key");
    }

    #[test]
    fn a_settings_pane_is_its_own_program_in_the_bundle() {
        let with = |section: &str| PHOTOS.replace("implements = [\"share-target\"]", &format!("implements = [\"share-target\", \"app-settings\"]\n\n{section}"));
        let m = Manifest::from_str(&with("[roles.app-settings]\nentry = \"bin/photos-settings\"\ndata = \"var/db/photos\"")).unwrap();
        assert!(crate::validate(&m).is_ok(), "{:?}", crate::validate(&m).errors);
        assert_eq!(m.roles.as_ref().unwrap().app_settings.as_ref().unwrap().entry, "bin/photos-settings");
        assert!(!crate::validate(&Manifest::from_str(&with("")).unwrap()).is_ok(), "the role without its section");
        for bad in ["/bin/x", "../x", "bin/../../x", "", "bin/photos"] {
            let m = Manifest::from_str(&with(&format!("[roles.app-settings]\nentry = {bad:?}\ndata = \"var/db/photos\""))).unwrap();
            assert!(!crate::validate(&m).is_ok(), "{bad}");
        }
        for bad in ["", "/var/db", "var/../etc", "./var", "dev/x", "atrium/sockets", "a/b/c/d/e/f/g/h/i", "var//db"] {
            let m = Manifest::from_str(&with(&format!("[roles.app-settings]\nentry = \"bin/x\"\ndata = {bad:?}"))).unwrap();
            assert!(!crate::validate(&m).is_ok(), "data {bad}");
        }
        assert!(Manifest::from_str(&with("[roles.app-settings]\nentry = \"bin/x\"")).is_err(), "data is required");
        let without = PHOTOS.replace("implements = [\"share-target\"]", "implements = [\"share-target\"]\n\n[roles.app-settings]\nentry = \"bin/x\"\ndata = \"var/db/x\"");
        assert!(!crate::validate(&Manifest::from_str(&without).unwrap()).is_ok(), "the section without the role");
        assert!(Manifest::from_str(&with("[roles.app-settings]\nentry = \"bin/x\"\ndata = \"var/db/x\"\ncapabilities = 1")).is_err(), "an unknown key");
    }

    #[test]
    fn workers_roles_ipc_parse_and_validate() {
        let m = Manifest::from_str(PHOTOS).unwrap();
        let r = crate::validate(&m);
        assert!(r.is_ok(), "{:?}", r.errors);
        assert_eq!(m.workers.len(), 2);
        let d = m.worker("decode").unwrap();
        assert_eq!((d.input, d.lifetime, d.isolation), (crate::schema::WorkerInput::Fd, crate::schema::WorkerLifetime::Call, crate::schema::WorkerIsolation::Jail));
        assert_eq!(m.worker("index").unwrap().isolation, crate::schema::WorkerIsolation::Capsicum);
        assert_eq!(m.roles.as_ref().unwrap().implements, ["share-target"]);
        assert_eq!(m.capabilities.embeds.as_deref().unwrap(), ["picker", "doc-viewer"]);
        assert_eq!(m.capabilities.arca, Some(true));
        assert!(m.capabilities.extra.is_empty(), "embeds and arca are known keys");
    }

    #[test]
    fn a_worker_can_hold_no_capability_and_unknown_keys_are_refused() {
        let with_caps = PHOTOS.replace("cpu    = \"10s\"", "cpu    = \"10s\"\ncapabilities = { network = \"full\" }");
        assert!(Manifest::from_str(&with_caps).is_err(), "a worker's capabilities");
        assert!(Manifest::from_str(&format!("{PHOTOS}\n[plugins]\nx = 1\n")).is_err(), "an unknown section");
        assert!(Manifest::from_str(&PHOTOS.replace("implements", "implement")).is_err(), "an unknown key in [roles]");
    }

    #[test]
    fn bad_workers_are_errors() {
        for (from, to) in [
            ("name   = \"index\"", "name   = \"decode\""),
            ("entry  = \"bin/photos-decode\"", "entry  = \"../x\""),
            ("entry  = \"bin/photos-decode\"", "entry  = \"bin/photos\""),
            ("name   = \"decode\"", "name   = \"Decode\""),
            ("memory = \"512M\"", "memory = \"lots\""),
            ("com.example.photos.library/1", "org.other.thing/1"),
            ("org.atrium.notify/1", "org.atrium.notify"),
        ] {
            let m = Manifest::from_str(&PHOTOS.replacen(from, to, 1)).unwrap();
            assert!(!crate::validate(&m).is_ok(), "{to}");
        }
    }

    #[test]
    fn old_manifests_are_unchanged() {
        let m = Manifest::from_str("[app]\nid = \"org.x.y\"\nname = \"Y\"\nversion = \"1\"\nentry = \"y\"\n").unwrap();
        assert!(m.workers.is_empty() && m.roles.is_none() && m.ipc.is_none());
        assert!(crate::validate(&m).is_ok());
    }
}

/// A media type a share target takes: `type/subtype` in `a-z 0-9 . + -`
/// (lower case, as Tabula's offers are), `type/*`, or `*/*`.
pub fn is_mime_pattern(t: &str) -> bool {
    let part = |p: &str| !p.is_empty() && p.len() <= 63
        && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-'));
    match t.split_once('/') {
        Some(("*", "*")) => true,
        Some((ty, "*")) => part(ty),
        Some((ty, sub)) => part(ty) && part(sub),
        None => false,
    }
}

#[cfg(test)]
mod extra_libs_tests {
    use crate::schema::{glob_match, valid_extra_lib};

    #[test]
    fn extra_libs() {
        let m = crate::Manifest::from_str("[app]\nid = \"a.b\"\nname = \"A\"\nversion = \"1\"\nentry = \"bin/a\"\n\n[bundle]\nextra-libs = [\"libvulkan.so.1\", \"libp_*.so\"]\n").unwrap();
        assert_eq!(m.bundle.as_ref().unwrap().extra_libs, vec!["libvulkan.so.1", "libp_*.so"]);
        assert!(crate::validate(&m).is_ok());
        let bad = crate::Manifest::from_str("[app]\nid = \"a.b\"\nname = \"A\"\nversion = \"1\"\nentry = \"bin/a\"\n\n[bundle]\nextra-libs = [\"../../etc/x.so\"]\n").unwrap();
        assert!(!crate::validate(&bad).is_ok());
        for p in ["/lib/libc.so.7", "libx", ".so", "lib x.so", ""] {
            assert!(!valid_extra_lib(p), "{p}");
        }
        assert!(glob_match("libp_*.so", "libp_alsa.so"));
        assert!(glob_match("libvulkan.so.?", "libvulkan.so.1"));
        assert!(!glob_match("libp_*.so", "libp_alsa.so.1"));
        assert!(!glob_match("libp_*.so", "libq_alsa.so"));
    }

    /// The 2026-11-24 review's proof of concept: an entry that closes the
    /// jail's exec.start string and adds an exec.prestart. Every entry field
    /// refuses it, including `[bundle].entry`, which was not checked at all.
    #[test]
    fn entries_are_plain_paths() {
        let evil = r#"bin/y\"; exec.prestart = \"/usr/bin/touch /root/pwned"#;
        let base = "[app]\nid = \"org.x.y\"\nname = \"Y\"\nversion = \"1\"\n";
        let app = crate::Manifest::from_str(&format!("{base}entry = \"{evil}\"\n")).unwrap();
        assert!(crate::validate::validate(&app).errors.iter().any(|e| e.starts_with("[app].entry")), "{:?}", crate::validate::validate(&app).errors);
        let bundle = crate::Manifest::from_str(&format!("{base}entry = \"bin/y\"\n\n[bundle]\nentry = \"{evil}\"\n")).unwrap();
        assert!(crate::validate::validate(&bundle).errors.iter().any(|e| e.starts_with("[bundle].entry")), "{:?}", crate::validate::validate(&bundle).errors);
        let worker = crate::Manifest::from_str(&format!(
            "{base}entry = \"bin/y\"\n\n[[workers]]\nname = \"w\"\nentry = \"{evil}\"\n")).unwrap();
        assert!(crate::validate::validate(&worker).errors.iter().any(|e| e.contains(".entry")), "{:?}", crate::validate::validate(&worker).errors);
        for bad in ["bin/a b", "bin/$x", "bin/a\\b", "bin//a", "./bin/a", "bin/a\n"] {
            assert!(!crate::validate::is_safe_entry(bad), "{bad:?}");
        }
        for good in ["bin/atrium-mail", "bin/a.b_c+d-e", "y"] {
            assert!(crate::validate::is_safe_entry(good), "{good:?}");
        }
    }

    #[test]
    fn game_mode_hints_parse_and_validate_strictly() {
        let base = "[app]\nid = \"org.example.game\"\nname = \"Game\"\nversion = \"1.0.0\"\nentry = \"bin/game\"\n";
        let m_cat = crate::Manifest::from_str(&format!("{base}category = \"game\"\n")).unwrap();
        assert!(crate::validate(&m_cat).is_ok());
        assert!(m_cat.has_game_hint());

        let m_perf = crate::Manifest::from_str(&format!("{base}\n[performance]\nprofile = \"interactive-realtime\"\n")).unwrap();
        assert!(crate::validate(&m_perf).is_ok());
        assert!(m_perf.has_game_hint());

        let m_media = crate::Manifest::from_str(&format!("{base}\n[performance]\nprofile = \"media-playback\"\n")).unwrap();
        assert!(crate::validate(&m_media).is_ok());
        assert!(!m_media.has_game_hint());

        let m_none = crate::Manifest::from_str(base).unwrap();
        assert!(crate::validate(&m_none).is_ok());
        assert!(!m_none.has_game_hint());

        // Strict validation rejects unknown categories, unknown profiles, empty [performance], or unknown keys.
        for bad_cat in ["\"Game\"", "\"system\"", "\"\"", "\"game\\n\""] {
            let m = crate::Manifest::from_str(&format!("{base}category = {bad_cat}\n")).unwrap();
            let rep = crate::validate(&m);
            assert!(!rep.is_ok(), "bad category {bad_cat} must fail: {rep:?}");
            assert!(rep.errors.iter().any(|e| e.contains("[app].category")), "{rep:?}");
        }
        for bad_prof in ["\"realtime\"", "\"Interactive-Realtime\"", "\"\"", "\"unlimited\""] {
            let m = crate::Manifest::from_str(&format!("{base}\n[performance]\nprofile = {bad_prof}\n")).unwrap();
            let rep = crate::validate(&m);
            assert!(!rep.is_ok(), "bad profile {bad_prof} must fail: {rep:?}");
            assert!(rep.errors.iter().any(|e| e.contains("[performance].profile")), "{rep:?}");
        }
        let empty_perf = crate::Manifest::from_str(&format!("{base}\n[performance]\n")).unwrap();
        assert!(!crate::validate(&empty_perf).is_ok());
        assert!(crate::Manifest::from_str(&format!("{base}\n[performance]\nextra = 1\n")).is_err());
    }

    #[test]
    fn capability_paths_reject_traversal_injection_and_reserved_roots() {
        let base = "[app]\nid = \"org.example.cap\"\nname = \"Cap\"\nversion = \"1.0.0\"\nentry = \"bin/cap\"\n";

        let ok_manifest = crate::Manifest::from_str(&format!(
            "{base}\n[capabilities]\nfilesystem = [\"~/Documents\", \"/usr/share/atrium-edit\"]\n[capabilities.fonts]\nmode = \"read-only\"\npaths = [\"/usr/share/fonts\"]\n"
        )).unwrap();
        assert!(crate::validate(&ok_manifest).is_ok(), "{:?}", crate::validate(&ok_manifest));

        for bad_fs in [
            "~/../etc/passwd",
            "/usr/share/../../etc",
            "~/./secret",
            "~/Docs\\\"; exec.prestart=\\\"id",
            "~/a;b",
            "~/a$HOME",
            "~/has space",
            "/usr/share/fonts\\nfoo",
            "/dev",
            "/atrium",
            "/var/lib/tessera",
            "/atrium/sockets",
        ] {
            let m = crate::Manifest::from_str(&format!(
                "{base}\n[capabilities]\nfilesystem = [\"{bad_fs}\"]\n"
            )).unwrap();
            let rep = crate::validate(&m);
            assert!(!rep.is_ok(), "filesystem path {bad_fs:?} must fail validation");
        }

        for bad_font in [
            "/usr/share/fonts/../../etc",
            "/usr/share/fonts/./sub",
            "/usr/share/fonts\\nfoo",
            "/usr/share/fonts;id",
            "/usr/share/fonts$HOME",
            "/usr/share/fonts space",
            "/dev",
            "/atrium/fonts",
        ] {
            let m = crate::Manifest::from_str(&format!(
                "{base}\n[capabilities.fonts]\nmode = \"read-only\"\npaths = [\"{bad_font}\"]\n"
            )).unwrap();
            let rep = crate::validate(&m);
            assert!(!rep.is_ok(), "fonts.paths entry {bad_font:?} must fail validation");
        }
    }

    #[test]
    fn duration_and_size_reject_multibyte_utf8_without_panicking() {
        let base = "[app]\nid = \"org.example.utf8\"\nname = \"Utf8\"\nversion = \"1.0.0\"\nentry = \"bin/app\"\n";

        for good_mem in ["512M", "2G", "16K"] {
            let m = crate::Manifest::from_str(&format!(
                "{base}\n[resources]\nmemory = \"{good_mem}\"\n"
            )).unwrap();
            assert!(crate::validate(&m).is_ok(), "{good_mem:?} should be valid");
        }
        for good_dur in ["120s", "5m", "1h"] {
            let m = crate::Manifest::from_str(&format!(
                "{base}\n[setup]\ncommand = \"scripts/a.sh\"\ntimeout = \"{good_dur}\"\n"
            )).unwrap();
            assert!(crate::validate(&m).is_ok(), "{good_dur:?} should be valid");
        }

        for bad_mem in ["51Ϋ", "Ϋ", "+512M", "0M", "M"] {
            let m = crate::Manifest::from_str(&format!(
                "{base}\n[resources]\nmemory = \"{bad_mem}\"\n"
            )).unwrap();
            let rep = crate::validate(&m);
            assert!(!rep.is_ok(), "memory {bad_mem:?} must be rejected without panicking");
        }
        for bad_dur in ["120Ϋ", "Ϋ", "+120s", "0s", "s"] {
            let m = crate::Manifest::from_str(&format!(
                "{base}\n[setup]\ncommand = \"scripts/a.sh\"\ntimeout = \"{bad_dur}\"\n"
            )).unwrap();
            let rep = crate::validate(&m);
            assert!(!rep.is_ok(), "timeout {bad_dur:?} must be rejected without panicking");
        }
    }

    #[test]
    fn shader_compiler_syscall_profile_validates_without_errors_or_warnings() {
        let base = "[app]\nid = \"org.atrium.shader-compile\"\nname = \"Shader Compiler\"\nversion = \"1.0.0\"\nentry = \"bin/atrium-shader-compile\"\n";

        let m = crate::Manifest::from_str(&format!(
            "{base}\n[capabilities]\nsyscalls = \"shader-compiler\"\n"
        )).unwrap();
        let report = crate::validate(&m);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(m.capabilities.restricted().is_empty());

        let setup_m = crate::Manifest::from_str(&format!(
            "{base}\n[setup]\ncommand = \"bin/atrium-shader-compile\"\n[setup.capabilities]\nsyscalls = \"shader-compiler\"\n"
        )).unwrap();
        let setup_report = crate::validate(&setup_m);
        assert!(setup_report.errors.is_empty(), "{:?}", setup_report.errors);
        assert!(setup_report.warnings.is_empty(), "{:?}", setup_report.warnings);

        // Negative controls: unknown class warns, develop errors, gpu-device-executor is restricted, bad syntax errors.
        let unknown = crate::Manifest::from_str(&format!(
            "{base}\n[capabilities]\nsyscalls = \"unknown-profile\"\n"
        )).unwrap();
        let unknown_rep = crate::validate(&unknown);
        assert!(unknown_rep.errors.is_empty(), "{:?}", unknown_rep.errors);
        assert!(
            unknown_rep.warnings.iter().any(|w| w.contains("not one of the shipped classes")),
            "expected shipped-class warning, got {:?}",
            unknown_rep.warnings
        );

        let develop = crate::Manifest::from_str(&format!(
            "{base}\n[capabilities]\nsyscalls = \"develop\"\n"
        )).unwrap();
        let develop_rep = crate::validate(&develop);
        assert!(
            develop_rep.errors.iter().any(|e| e.contains("develop")),
            "expected develop error, got {:?}",
            develop_rep.errors
        );

        let gpu_exec = crate::Manifest::from_str(&format!(
            "{base}\n[capabilities]\nsyscalls = \"gpu-device-executor\"\n"
        )).unwrap();
        let gpu_exec_rep = crate::validate(&gpu_exec);
        assert!(
            gpu_exec_rep.warnings.iter().any(|w| w.contains("restricted")),
            "expected restricted warning, got {:?}",
            gpu_exec_rep.warnings
        );
        assert_eq!(gpu_exec.capabilities.restricted(), vec!["syscalls = gpu-device-executor"]);

        let bad_syntax = crate::Manifest::from_str(&format!(
            "{base}\n[capabilities]\nsyscalls = \"Bad;Name\"\n"
        )).unwrap();
        let bad_syntax_rep = crate::validate(&bad_syntax);
        assert!(!bad_syntax_rep.is_ok(), "invalid profile syntax must fail validation");
    }

    #[test]
    fn shipped_jaild_policy_defines_locked_down_shader_compiler_profile() {
        let policy_path = format!("{}/../../etc/jaild.policy.toml", env!("CARGO_MANIFEST_DIR"));
        let raw = std::fs::read_to_string(&policy_path)
            .unwrap_or_else(|e| panic!("failed to read {policy_path}: {e}"));
        let policy: toml::Value = toml::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to parse {policy_path}: {e}"));

        let profiles = policy["sysfil"]["profiles"]
            .as_table()
            .expect("sysfil.profiles table");
        let sc = profiles
            .get("shader-compiler")
            .and_then(|v| v.as_table())
            .expect("[sysfil.profiles.shader-compiler] table must exist");
        let include: Vec<&str> = sc
            .get("include")
            .and_then(|v| v.as_array())
            .expect("shader-compiler.include array")
            .iter()
            .map(|v| v.as_str().expect("string include"))
            .collect();
        assert_eq!(include, vec!["base"]);
        for forbidden_key in ["syscalls", "ioctls", "families", "sockopts"] {
            assert!(
                !sc.contains_key(forbidden_key),
                "shader-compiler must not widen beyond base with {forbidden_key}"
            );
        }

        assert_eq!(
            policy["sysfil_class_modes"]["shader-compiler"].as_integer(),
            Some(2),
            "shader-compiler must enforce deny mode (2) in [sysfil_class_modes]"
        );

        let base = profiles
            .get("base")
            .and_then(|v| v.as_table())
            .expect("[sysfil.profiles.base] table");
        let base_syscalls: Vec<&str> = base["syscalls"]
            .as_array()
            .expect("base.syscalls")
            .iter()
            .map(|v| v.as_str().expect("syscall string"))
            .collect();
        for forbidden_sc in ["fork", "vfork", "pdfork", "rfork", "wait4", "wait6"] {
            assert!(
                !base_syscalls.contains(&forbidden_sc),
                "base must not include process-spawning syscall {forbidden_sc}"
            );
        }
        let base_families: Vec<&str> = base["families"]
            .as_array()
            .expect("base.families")
            .iter()
            .map(|v| v.as_str().expect("family string"))
            .collect();
        assert_eq!(base_families, vec!["unix"]);
    }
}

