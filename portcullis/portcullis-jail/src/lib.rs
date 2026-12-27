//! portcullis-jail — translate an atrium.toml `Manifest` into a
//! jail.conf section + mount + devfs ruleset.
//!
//! Pure Rust. Does NOT invoke `jail(8)` — that's the CLI's
//! responsibility (so this crate stays unit-testable on macOS host).
//!
//! See `docs/spec/portcullis.md` §5 for the per-capability
//! translation table this implements.

pub mod capabilities;
pub mod config;

use std::path::PathBuf;

use thiserror::Error;

use portcullis_toml::Manifest;

pub use config::{JailConfig, MountSpec, Value};

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("unsupported graphics value: {0:?}")]
    UnsupportedGraphics(String),
    #[error("filesystem path {0:?} could not be resolved (check ~/ expansion)")]
    UnresolvedFilesystemPath(String),
    #[error("internal: {0}")]
    Internal(&'static str),
}

/// The devfs ruleset every portcullis app and one-shot jail is mounted with:
/// `atrium_app` in etc/atrium.devfs.rules — hide the host's /dev, unhide the
/// basics and the pty/fd set.
///
/// ★★★ This was the literal 99, "Phase 4 manages allocation", and no ruleset 99
/// was ever defined. A devfs mounted with an unloaded ruleset hides NOTHING, so
/// every app and every one-shot worker saw the host's entire /dev — raw disks,
/// mem/kmem, bpf (measured 2026-09-22; a root process in such a jail read the
/// host's disk). The number now names a ruleset that exists, and callers refuse
/// to create a jail if it is not loaded (`portcullis_mounts::ensure_devfs_isolation`, and jaild itself).
pub const APP_DEVFS_RULESET: u32 = 22;

/// Inputs the builder needs that aren't in the manifest.
pub struct BuildOpts {
    /// On-host path to the per-jail tree (rootfs union mount root).
    pub root_path:    PathBuf,
    /// On-host path where service sockets live (typically
    /// /atrium/sockets/). Capability mounts pull individual sockets
    /// from here.
    pub host_sockets: PathBuf,
    /// User home directory (for ~/-prefixed filesystem caps).
    pub user_home:    PathBuf,
    /// The name the app process RUNS AS — the dedicated, non-root per-app uid's
    /// account (not the human; see portcullis.md §9.0). Drives `exec.jail_user`.
    pub user_name:    String,
    /// devfs ruleset id this jail's /dev is mounted with — normally
    /// [`APP_DEVFS_RULESET`]. Capability device grants are NOT folded into it:
    /// `build` applies them to this jail's own devfs mount (see there), so one
    /// shared ruleset serves every app.
    pub devfs_ruleset: u32,
    /// ★★ AN INSTANCE TAG, for apps that run MORE THAN ONE JAIL AT A TIME.
    ///
    /// Jail names were derived from the app id alone, which silently assumes
    /// one live jail per app. That holds for a desktop application and fails
    /// completely for a worker pool: the Navigator's backend runs one jailed
    /// document worker PER DOCUMENT (atrium-navigator-backend.md §2, "one
    /// jail per document is the default, not a mitigation"), so sixteen open
    /// pages are sixteen concurrent jails of the same app. Without a
    /// per-instance name they collide on the jail name, and `jail -c` on an
    /// existing name reconfigures the running jail instead of creating one —
    /// two documents would end up sharing a jail, which is the exact property
    /// the design exists to prevent.
    ///
    /// `None` reproduces the single-instance name exactly, so nothing that
    /// launches an ordinary app changes.
    ///
    /// The HOSTNAME deliberately does not take the tag: it is what the app
    /// sees of itself, and a document worker should not be able to read which
    /// slot it was given.
    pub instance: Option<String>,
    /// ★★ WHETHER THE JAIL OUTLIVES ITS PROCESSES.
    ///
    /// `true` is right for an application: jail(8) must keep the jail while
    /// `exec.start` runs, and the launcher removes it afterwards.
    ///
    /// `false` is right for a unit of work, and fixes a whole class of
    /// wreckage rather than working around it. With `persist = true` a
    /// launcher that is KILLED never reaches its teardown, and the kernel
    /// keeps a named, process-less jail forever — a husk that poisons its
    /// instance tag for the next worker, and that the memory federation
    /// happily budgets and pins an rctl rule to. Both of those were found and
    /// patched around separately before the cause was addressed here. With
    /// `persist = false` the jail is removed the moment its last process
    /// exits, so killing the launcher cleans up by construction: the worker
    /// sees EOF on the pipe that died with its parent, exits, and the jail
    /// goes with it.
    pub persist: bool,
    /// ★★★ The host identity the jail reports — synthetic, per app, never the
    /// real machine's (portcullis_identity; portcullis.md §9.1c). REQUIRED, not
    /// defaulted: a launch path that forgot it would run apps with hostid 0 and
    /// a zero UUID, and making it a compile error is how every entrance is
    /// covered.
    pub host_identity: portcullis_identity::HostIdentity,
    /// ★ The jail's system call filter (docs/spec/jail-sysfil.md), already
    /// resolved from jaild's policy for [`sysfil_class`] of the manifest.
    /// Rendered as `sysfil.*` jail parameters, so the filter exists before
    /// jail(8) attaches the first process. REQUIRED like `host_identity`:
    /// `None` is a decision the launch path makes (no kernel support, a dev
    /// dry run), never a default it forgot.
    pub sysfil: Option<jaild_policy::SysfilParams>,
}

/// The system call filter class for a manifest (jail-sysfil.md §5.2): the
/// `syscalls` capability if it names one (its `-networked` variant where
/// one exists and the app has a `network` capability other than `none`),
/// else `networked` for an app with such a capability, else `app`.
pub fn sysfil_class(caps: &portcullis_toml::Capabilities) -> String {
    let network = matches!(
        caps.network.as_ref().map(|n| n.mode()),
        Some(portcullis_toml::NetworkCap::Loopback) | Some(portcullis_toml::NetworkCap::Full)
    );
    match &caps.syscalls {
        /* A Windows class says how the program runs, not what it reaches:
         * with a network grant it is that class plus the network's calls. */
        Some(c) if network && NETWORKED_VARIANT.contains(&c.as_str()) => format!("{c}-networked"),
        Some(c) => c.clone(),
        None if network => "networked".into(),
        None => "app".into(),
    }
}

/// The named classes that have a `-networked` variant in jaild's policy.
const NETWORKED_VARIANT: [&str; 2] = ["windows", "windows-spawn"];

pub(crate) fn sanitize_jail_tag_char(c: char) -> char {
    if c.is_ascii_alphanumeric() { c } else { '_' }
}

pub(crate) fn sanitize_jaild_char(c: char) -> char {
    let c = c.to_ascii_lowercase();
    if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' }
}

pub(crate) fn jaild_name_fits(app_len: usize, tag_len: usize) -> bool {
    4usize
        .checked_add(app_len)
        .and_then(|n| n.checked_add(2))
        .and_then(|n| n.checked_add(tag_len))
        .is_some_and(|n| n <= 64)
}

pub(crate) fn jaild_prefix_fits(app_len: usize) -> bool {
    app_len > 0 && jaild_name_fits(app_len, 1)
}

/// Jail name for one instance of an app.
///
/// ★ The tag is sanitized the same way the id is. A caller that passed a
/// dotted or slashed instance tag would otherwise produce a name jail(8)
/// reads as a HIERARCHY — `a.b` is a child jail of `a` — turning a naming
/// convenience into a nesting bug.
pub fn jail_name_for_instance(app_id: &str, instance: Option<&str>) -> String {
    let base = jail_name_from_app_id(app_id);
    match instance {
        None => base,
        Some(tag) => {
            let tag: String = tag.chars().map(sanitize_jail_tag_char).collect();
            format!("{base}__{tag}")
        }
    }
}

/// The jaild-lane name for a one-shot instance: `app-<id>--<tag>`.
///
/// jaild accepts only `[a-z0-9-]`, a known prefix and at most 64 bytes
/// (jaild/src/validator.rs), and its one-shot rule trusts an `app-` jail whose
/// root is exactly `/var/lib/atrium/jails/<name>` — so the name IS the root's
/// last component, and must be jaild-valid by construction rather than
/// rejected at the socket. Every other character becomes `-`; the `--`
/// separates id from tag. `None` when the result would exceed jaild's limit —
/// refused, never truncated, because a truncated name could collide with
/// another app's.
///
/// ★ Two ids that differ only in punctuation (`org.a-b`, `org.a.b`) map to one
/// name. A collision is refused as "already running" at creation, never merged.
pub fn jaild_instance_name(app_id: &str, instance: Option<&str>) -> Option<String> {
    let tag = instance.unwrap_or("0");
    if !jaild_name_fits(app_id.len(), tag.len()) {
        return None;
    }
    let clean = |s: &str| -> String { s.chars().map(sanitize_jaild_char).collect() };
    let name = format!("app-{}--{}", clean(app_id), clean(tag));
    (name.len() <= 64).then_some(name)
}

/// The prefix every one-shot instance of `app_id` shares — what a memory
/// federation pool for the app matches (`memfed --pools-from`). ★ `None`
/// when the id is too long to name an instance at all — never an empty
/// prefix, which would match every jail on the machine.
pub fn jaild_instance_prefix(app_id: &str) -> Option<String> {
    let n = jaild_instance_name(app_id, Some("x"))?;
    n.strip_suffix('x')
        .filter(|p| {
            p.strip_prefix("app-")
                .and_then(|rest| rest.strip_suffix("--"))
                .is_some_and(|core| jaild_prefix_fits(core.len()))
        })
        .map(str::to_string)
}

/// FreeBSD jail names use dots as hierarchy separators. Atrium app
/// IDs are reverse-DNS-style and contain dots. Sanitize by replacing
/// dots with underscores. The hostname keeps the original id.
pub fn jail_name_from_app_id(app_id: &str) -> String {
    app_id.replace('.', "_")
}

/// Build a JailConfig from a parsed manifest. Pure transformation;
/// no I/O.
pub fn build(manifest: &Manifest, opts: &BuildOpts) -> Result<JailConfig, BuildError> {
    let jail_name = jail_name_for_instance(&manifest.app.id, opts.instance.as_deref());
    let mut jc = JailConfig::new(jail_name, opts.root_path.clone());

    /* Defaults every Atrium jail wants. */
    jc.set("host.hostname", Value::String(manifest.app.id.clone()));
    jc.set("host.hostid",   Value::Number(opts.host_identity.hostid as i64));
    jc.set("host.hostuuid", Value::String(opts.host_identity.hostuuid.clone()));
    jc.set("persist",       Value::Bool(opts.persist));
    jc.set("mount.devfs",   Value::Bool(true));
    jc.set("devfs_ruleset", Value::Number(opts.devfs_ruleset as i64));
    jc.set("exec.clean",    Value::Bool(true));
    /* Atrium apps run as the calling user (host-managed identity),
     * not as a user with a passwd entry inside the jail. Tell jail(8)
     * to look up exec.jail_user from the host's /etc/passwd, not the
     * jail's. Without this, jails with no /etc/passwd in their tree
     * fail at jail-create time with "getpwnam: No such file or
     * directory".
     *
     * Polarity per jail.conf(5): exec.system_jail_user = true
     * looks in the SYSTEM passwd (host); false looks in the JAIL's
     * passwd (default for back-compat). We want the host lookup. */
    jc.set("exec.system_jail_user", Value::Bool(true));
    /* exec.jail_user names the user the entry runs as inside the
     * jail. Combined with exec.system_jail_user=true, jail(8) looks
     * the name up in the HOST's passwd to get the uid, and the entry
     * runs as that uid. portcullisd's per-user multi-tenancy passes
     * the connecting user through opts.user_name and lands here, so
     * an app launched by alice runs as uid(alice). */
    jc.set("exec.jail_user", Value::String(opts.user_name.clone()));
    /* exec.start runs the app's entry. Inside the jail, rootfs is
     * mounted at /, so the manifest's relative entry path becomes
     * /<entry> in the jail's namespace.
     *
     * Apps that want rc.d helpers ship a wrapper script as their
     * entry that does `/etc/rc; exec /usr/local/bin/myapp`. We
     * don't force /etc/rc on every jail — minimal app trees with
     * no /etc/rc would fail to launch. (Spec §3.5 documents the
     * patterns.) */
    jc.set("exec.start", Value::String(format!("/{}", manifest.entry())));

    /* Apply each declared capability. */
    capabilities::apply_all(&manifest.capabilities, &mut jc, opts)?;
    /* An app with `[[workers]]` or `decoders` reaches portcullisd's
     * worker-call socket, which takes WorkerCall (its own workers) and
     * SystemWorker (the decoders it names) and nothing else. (A worker's
     * own jail is built from a manifest with neither, so it does not.) */
    if !manifest.workers.is_empty() || manifest.capabilities.decoders.as_ref().is_some_and(|d| !d.is_empty()) {
        capabilities::apply_socket("workers", &mut jc, opts);
    }
    /* `embeds` (app-composition.md §5.1): limend's socket. limend checks
     * each role against this manifest; the mount only lets it ask. */
    if manifest.capabilities.embeds.as_ref().is_some_and(|e| !e.is_empty()) {
        capabilities::apply_socket("limen", &mut jc, opts);
    }

    /* ★★ Capability device grants, applied to THIS jail's devfs mount.
     *
     * Capabilities have always recorded devfs actions (audio unhides dsp*,
     * input unhides input/event*, …) and nothing ever applied them: the
     * per-jail rules were rendered as devfs.rules text and never loaded, and
     * the ruleset the jail was mounted with (99) did not exist. Apps got their
     * devices only because nothing was hidden at all. With a real baseline
     * ruleset those grants must actually happen, per jail.
     *
     * `devfs -m <mnt> rule apply <rule>` applies one rule to one mount without
     * adding it to any ruleset, so no ruleset numbers are allocated per app.
     * exec.prestart, because jail(8) mounts devfs BEFORE prestart and creates
     * the jail AFTER it (usr.sbin/jail/jail.c, create sequence): the grants are
     * in place before anything can run inside. `&&` so a rule that fails to
     * apply fails the launch rather than starting an app without its device. */
    if !jc.devfs_actions.is_empty() {
        let dev = opts.root_path.join("dev");
        let cmds: Vec<String> = jc.devfs_actions.iter()
            .map(|a| format!("devfs -m {} rule apply {}", dev.display(), a.line))
            .collect();
        jc.set("exec.prestart", Value::String(cmds.join(" && ")));
    }

    /* The app's derived MAC for a pending network (never the real NIC's). */
    if jc.needs_routed_net.is_some() {
        jc.needs_routed_net = Some(opts.host_identity.mac.clone());
        jc.routed_net_spec = manifest.capabilities.network.clone()
            .map(|s| (manifest.app.id.clone(), s));
    }

    /* Local time: a copy of the machine's zone file at /etc/localtime, so
     * localtime(3) in an app gives the person's time rather than UTC. Public
     * data, so no capability asks for it. None set (UTC): nothing copied. */
    if let Some(zone) = system_zone() {
        jc.copies.push((zone, opts.root_path.join("etc/localtime")));
    }

    /* The system call filter, fixed at creation (jail-sysfil.md §3.2). */
    if let Some(f) = &opts.sysfil {
        jc.set("sysfil.mode", Value::Number(f.mode as i64));
        for (key, val) in [("sysfil.syscalls", &f.syscalls), ("sysfil.ioctls", &f.ioctls),
                           ("sysfil.sockopts", &f.sockopts), ("sysfil.families", &f.families)] {
            if let Some(v) = val {
                jc.set(key, Value::String(v.clone()));
            }
        }
    }

    /* Network defaults to "none" if no capability set it. */
    if !jc.has_set("vnet") {
        capabilities::apply_network(portcullis_toml::NetworkCap::None, &mut jc);
    }

    Ok(jc)
}

/// The machine's time zone file: /etc/localtime, or the zoneinfo file it
/// links to. Nothing else is accepted, so a link elsewhere mounts nothing.
pub fn system_zone() -> Option<std::path::PathBuf> {
    let p = std::fs::canonicalize("/etc/localtime").ok()?;
    let ok = (p == std::path::Path::new("/etc/localtime") || p.starts_with("/usr/share/zoneinfo/"))
        && std::fs::metadata(&p).is_ok_and(|m| m.is_file());
    ok.then_some(p)
}

#[cfg(test)]
mod instance_prefix_tests {
    use super::*;
    #[test]
    fn the_prefix_matches_every_instance_and_nothing_else() {
        let p = jaild_instance_prefix("org.atrium.navigator.converter").unwrap();
        assert_eq!(p, "app-org-atrium-navigator-converter--");
        assert!(jaild_instance_name("org.atrium.navigator.converter", Some("conv123")).unwrap().starts_with(&p));
        assert!(!jaild_instance_name("org.atrium.navigator.converterx", Some("1")).unwrap().starts_with(&p));
        // Too long to name an instance: no prefix, never "" (which matches all).
        assert_eq!(jaild_instance_prefix(&"a".repeat(80)), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_jail_sanitizers_total_over_all_chars() {
        let c: char = kani::any();
        let dt = sanitize_jaild_char(c);
        assert!(dt.is_ascii_lowercase() || dt.is_ascii_digit() || dt == '-');

        let tg = sanitize_jail_tag_char(c);
        assert!(tg.is_ascii_alphanumeric() || tg == '_');
        assert_ne!(tg, '.');
        assert_ne!(tg, '/');
    }

    #[kani::proof]
    fn prove_jaild_name_and_prefix_length_bounds() {
        let app_len: usize = kani::any();
        let tag_len: usize = kani::any();
        let fits = jaild_name_fits(app_len, tag_len);
        if app_len > 58 || tag_len > 58 {
            assert!(!fits);
        } else {
            assert_eq!(fits, 4 + app_len + 2 + tag_len <= 64);
        }

        let p_fits = jaild_prefix_fits(app_len);
        assert_eq!(p_fits, app_len >= 1 && app_len <= 57);
    }
}
