//! libjail / libc syscall wrappers. The **only** module in this
//! crate that uses `unsafe`. Everything else stays under the
//! crate-root `#![forbid(unsafe_code)]`.
//!
//! Each function here:
//!   1. Takes safe Rust types only (`&str`, integers, owned `String`).
//!   2. Builds the C-side iovec / null-terminated strings inside.
//!   3. Calls the syscall.
//!   4. Returns a typed `Result`, never `errno` as a magic global.
//!
//! No memory is ever returned to the caller from these functions
//! (no raw pointers, no `Vec<u8>` aliasing C buffers). That keeps
//! the unsafe surface bounded to the body of each function.
//!
//! ## Why direct libc rather than a `jail` crate
//!
//! There are existing crates (`jail`, `freebsd-jail`) but the
//! smallest-TCB carve-out (LANGUAGE-POLICY.md) wants us to keep
//! deps to the auditable minimum. The full surface jaild needs
//! is `jail_set`, `jail_remove`, and (V1) `pdfork` + `execve` +
//! `setuid` — all small and stable. Wrapping them ourselves keeps
//! the trusted-code dep set to `libc + serde + serde_json + toml +
//! thiserror + log`.

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::{CStr, CString};
use std::io;

/// Flags for `jail_set(2)`. Mirrors `<sys/jail.h>` values.
pub const JAIL_CREATE: i32 = 0x01;
pub const JAIL_UPDATE: i32 = 0x02;
pub const JAIL_ATTACH: i32 = 0x04;
#[allow(dead_code)]
pub const JAIL_DYING:  i32 = 0x08;

#[cfg(target_os = "freebsd")]
extern "C" {
    /// `int jail_set(struct iovec *iov, unsigned int niov, int flags);`
    fn jail_set(iov: *mut libc::iovec, niov: u32, flags: i32) -> i32;

    /// `int jail_remove(int jid);`
    fn jail_remove(jid: i32) -> i32;

    /// `int jail_get(struct iovec *iov, unsigned int niov, int flags);`
    fn jail_get(iov: *mut libc::iovec, niov: u32, flags: i32) -> i32;
}

/* Stubs on non-FreeBSD (macOS host build for `cargo test` of
 * validator + protocol). Production targets are FreeBSD only. */
#[cfg(not(target_os = "freebsd"))]
#[allow(non_snake_case)]
unsafe fn jail_set(_iov: *mut libc::iovec, _niov: u32, _flags: i32) -> i32 {
    libc::__error().write(libc::ENOSYS);
    -1
}

#[cfg(not(target_os = "freebsd"))]
unsafe fn jail_remove(_jid: i32) -> i32 {
    libc::__error().write(libc::ENOSYS);
    -1
}

/// Resolve a jail's LIVE jid from its name via `jail_get(2)`, mirroring
/// libjail's `jail_getid`. This is REQUIRED for the reap path: exec'd
/// (persist=0) jails — every v2-governor-managed app jail — are recorded
/// in jaild state with sentinel jid 0 (the real jid is assigned by
/// `jail_set` inside the pdfork-child and never captured back by the
/// parent), so reaping by the stored jid hits `jail_attach(0)`. Looking
/// the running jid up by name sidesteps that. Returns None if no jail by
/// that name is currently running (already exited, or never created).
#[cfg(target_os = "freebsd")]
pub fn jail_id_by_name(name: &str) -> Option<i32> {
    jail_get_by_name(name, 0)
}

/// As [`jail_id_by_name`], but a jail that is going away (removed, its
/// mounts and sockets still draining) counts too.
#[cfg(target_os = "freebsd")]
pub fn jail_id_by_name_or_dying(name: &str) -> Option<i32> {
    jail_get_by_name(name, JAIL_DYING)
}

#[cfg(target_os = "freebsd")]
fn jail_get_by_name(name: &str, flags: i32) -> Option<i32> {
    let cname = CString::new(name).ok()?;
    let cname = cname.as_bytes_with_nul();
    // iov[0] = key "name", iov[1] = the name value. flags=0 = exact
    // match; the kernel returns the matching jail's jid (or -1).
    let key = b"name\0";
    let mut iov = [
        libc::iovec {
            iov_base: key.as_ptr() as *mut libc::c_void,
            iov_len:  key.len(),
        },
        libc::iovec {
            iov_base: cname.as_ptr() as *mut libc::c_void,
            iov_len:  cname.len(),
        },
    ];
    // SAFETY: both iov entries point into buffers (`key` static, `cname`
    // owned) that outlive the call; jail_get only reads them.
    let jid = unsafe { jail_get(iov.as_mut_ptr(), iov.len() as u32, flags) };
    if jid > 0 { Some(jid) } else { None }
}

#[cfg(not(target_os = "freebsd"))]
pub fn jail_id_by_name(_name: &str) -> Option<i32> {
    None
}

#[cfg(not(target_os = "freebsd"))]
pub fn jail_id_by_name_or_dying(_name: &str) -> Option<i32> {
    None
}

/// Spec for the V0 `jail_set` call. Mirrors the fields supported
/// in `protocol::CreateJailRequest`. Future fields (mounts,
/// devfs_ruleset, ip4, exec) will be added in V1 by adding more
/// iovec pairs in the `create_jail` body.
pub struct JailCreateSpec<'a> {
    pub name:           &'a str,
    pub path:           &'a str,
    pub persist:        i32,    // 0 or 1
    pub children_max:   i32,
    /// 0 = inherit host devfs (do NOT pass devfs_ruleset key to
    /// jail_set). Non-zero = pass that ruleset id.
    pub devfs_ruleset:  u32,
    /// IPv4 address for the jail in dotted-quad form (no CIDR).
    /// `None` = pass `ip4=disable` to jail_set; `Some(...)` =
    /// pass `ip4.addr=<addr>`. The host-side alias must already
    /// be present; this is just the jail_set parameter.
    pub ip4_addr:       Option<&'a str>,
    /// `true` = pass `ip4=JAIL_SYS_INHERIT` (share the host's addresses),
    /// overriding `ip4_addr`. Validator-gated to the inherit allowlist.
    pub ip4_inherit:    bool,
    /// `vnet=new` with no interfaces (NetworkConfig::Isolated). Excludes
    /// every ip4 setting — the kernel refuses IP restrictions on a vnet jail.
    pub isolated:       bool,
    /// `host.hostname` — always set (empty is no hostname at all).
    pub hostname:       &'a str,
    /// `host.hostid` / `host.hostuuid` — the synthetic identity (§9.1c).
    pub hostid:         Option<u32>,
    pub hostuuid:       Option<&'a str>,
    /// `allow.mlock`: processes in the jail may lock memory (mlock(2)).
    /// Validator-gated to `policy.mlock.allow_jails`; Arca needs it so no
    /// secret reaches swap or the zram compressor (arca.md §6.3).
    pub allow_mlock:    bool,
    /// `allow.tessera_keys`: the jail may use the Tessera keyring
    /// (/dev/tesserakeys, tessera-encryption.md §4.3). Validator-gated to
    /// `policy.tessera_keys.allow_jails`: arcad's jail alone.
    pub allow_tessera_keys: bool,
    /// `allow.tessera_backup`: the jail may open /dev/tessera_backup
    /// (backup.md §13.11). Validator-gated to
    /// `policy.tessera_backup.allow_jails`: horreumd's jail alone.
    pub allow_tessera_backup: bool,
    /// `allow.vmm`: the jail may create virtual machines (/dev/vmmctl).
    /// Validator-gated to `policy.vmm.allow_jails`: the Vaahana runtime.
    /// `allow.vmm_ppt` (PCI passthrough) is never set.
    pub allow_vmm: bool,
    /// A jail with a class (app, develop, terminal) gets its `allow.*` set
    /// explicitly rather than from the kernel's defaults, which allow
    /// `set_hostname` and `unprivileged_proc_debug`: no mount, raw sockets,
    /// chflags or hostname changes, `enforce_statfs = 2`, and
    /// `unprivileged_proc_debug` exactly as `allow_proc_debug` says.
    pub classed: bool,
    /// `allow.unprivileged_proc_debug`: a workspace, or an app started under
    /// the debugger, may debug its own processes.
    pub allow_proc_debug: bool,
    /// The kernel system call filter (`sysfil.*`, jail-sysfil.md). Only
    /// settable at creation; `None` = no filter.
    pub sysfil:         Option<&'a jaild_policy::SysfilParams>,
}

impl IovBuilder {
    /// The explicit `allow.*` set of a classed jail (see `JailCreateSpec::classed`).
    /// An unclassed jail with `allow_proc_debug` gets only that flag.
    fn add_allow_class(&mut self, spec: &JailCreateSpec) {
        if spec.classed {
            for p in ["allow.mount", "allow.raw_sockets", "allow.chflags", "allow.set_hostname"] {
                self.add_i32(p, 0);
            }
            self.add_i32("enforce_statfs", 2);
            self.add_i32("allow.unprivileged_proc_debug", i32::from(spec.allow_proc_debug));
        } else if spec.allow_proc_debug {
            self.add_i32("allow.unprivileged_proc_debug", 1);
        }
    }

    /// The host.* parameters. ★ `host.hostid` is an `unsigned long` in the
    /// kernel (kern_jail.c copies `sizeof(unsigned long)`), so it is passed as
    /// 8 native bytes — a 4-byte value would be rejected or misread.
    /// `sysfil.mode` is an int; the lists are strings the kernel parses
    /// once, at creation. A class left out stays unrestricted.
    fn add_sysfil(&mut self, spec: &JailCreateSpec) -> io::Result<()> {
        let Some(f) = spec.sysfil else { return Ok(()) };
        self.add_i32("sysfil.mode", f.mode);
        for (key, val) in [("sysfil.syscalls", &f.syscalls), ("sysfil.ioctls", &f.ioctls),
                           ("sysfil.sockopts", &f.sockopts), ("sysfil.families", &f.families)] {
            if let Some(v) = val {
                self.add_string(key, v)?;
            }
        }
        Ok(())
    }

    fn add_host_identity(&mut self, spec: &JailCreateSpec) -> io::Result<()> {
        self.add_string("host.hostname", spec.hostname)?;
        if let Some(id) = spec.hostid {
            self.add_bytes("host.hostid", (id as libc::c_ulong).to_ne_bytes().to_vec());
        }
        if let Some(u) = spec.hostuuid {
            self.add_string("host.hostuuid", u)?;
        }
        Ok(())
    }
}

/// Result of a successful `jail_set(JAIL_CREATE)`. The `jid` is
/// kernel-assigned and stable for the lifetime of the jail.
pub struct CreatedJail {
    pub jid: i32,
}

/// Make a persistent jail. Wraps `jail_set(2)` with `JAIL_CREATE`.
/// Returns the kernel-assigned jail id, or a typed error.
pub fn create_persistent_jail(spec: &JailCreateSpec) -> io::Result<CreatedJail> {
    let mut iob = IovBuilder::new();
    iob.add_string("name", spec.name)?;
    iob.add_string("path", spec.path)?;
    iob.add_i32   ("persist",      spec.persist);
    iob.add_i32   ("children.max", spec.children_max);
    if spec.devfs_ruleset != 0 {
        iob.add_u32("devfs_ruleset", spec.devfs_ruleset);
    }
    iob.add_network(spec.ip4_addr, spec.ip4_inherit, spec.isolated)?;
    iob.add_host_identity(spec)?;
    iob.add_sysfil(spec)?;
    if spec.allow_mlock {
        // A jail boolean takes an int value (kern_jail.c copies sizeof(int)).
        iob.add_i32("allow.mlock", 1);
    }
    if spec.allow_tessera_keys && tessera_keys_supported() {
        // Registered by tessera.ko. Without the module there is no keyring
        // to allow, and jail_set would refuse the unknown parameter, so the
        // jail (arcad's) is made without it rather than not at all.
        iob.add_i32("allow.tessera_keys", 1);
    }
    if spec.allow_tessera_backup && tessera_backup_supported() {
        // Registered by tessera.ko with backups in it; without it there is
        // no node to allow, so horreumd's jail is made without the grant
        // and horreumd says it can't reach the kernel.
        iob.add_i32("allow.tessera_backup", 1);
    }
    if spec.allow_vmm {
        // Registered by vmm.ko. Unlike the keyring above, a jail asked to
        // run VMs is refused rather than made without the grant.
        ensure_vmm_loaded()?;
        iob.add_i32("allow.vmm", 1);
    }
    iob.add_allow_class(spec);
    let mut errmsg = vec![0u8; 256];
    iob.add_buf("errmsg", &mut errmsg);
    let jid = iob.run(JAIL_CREATE, &errmsg)?;
    Ok(CreatedJail { jid })
}

/// Does the running kernel have the per-jail system call filter
/// (jail-sysfil.md)? Asks for the `sysfil.mode` jail parameter's sysctl,
/// which exists exactly when the kernel can take the parameter.
#[cfg(target_os = "freebsd")]
pub fn sysfil_supported() -> bool {
    let name = c"security.jail.param.sysfil.mode";
    let mut len: libc::size_t = 0;
    // SAFETY: a size query; no output buffer is written.
    unsafe {
        libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len,
                           std::ptr::null(), 0) == 0
    }
}

#[cfg(not(target_os = "freebsd"))]
pub fn sysfil_supported() -> bool { false }

/// Does the running kernel hide the host's network from a jail with
/// neither IPv4 nor IPv6 (atrium-os/freebsd-src `prison_netblind`)? Then
/// such a jail lists no interface, MAC, route or neighbour, and
/// [`NetworkConfig::Isolated`](crate::protocol::NetworkConfig::Isolated)
/// needs no empty vnet: about 1 ms to create and remove instead of ~70.
/// Asked once; the answer can't change while the kernel runs.
#[cfg(target_os = "freebsd")]
pub fn netblind_supported() -> bool {
    static ANSWER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ANSWER.get_or_init(|| {
        let name = c"kern.features.jail_netblind";
        let mut v: libc::c_int = 0;
        let mut len: libc::size_t = std::mem::size_of::<libc::c_int>();
        // SAFETY: v and len are valid for an int-sized read.
        let r = unsafe {
            libc::sysctlbyname(name.as_ptr(), (&mut v as *mut libc::c_int).cast(), &mut len,
                               std::ptr::null(), 0)
        };
        r == 0 && v == 1
    })
}

#[cfg(not(target_os = "freebsd"))]
pub fn netblind_supported() -> bool { false }

/// Is tessera.ko loaded, with its `allow.tessera_keys` jail parameter?
#[cfg(target_os = "freebsd")]
pub fn tessera_keys_supported() -> bool {
    let name = c"security.jail.param.allow.tessera_keys";
    let mut len: libc::size_t = 0;
    // SAFETY: a size query; no output buffer is written.
    unsafe {
        libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len,
                           std::ptr::null(), 0) == 0
    }
}

#[cfg(not(target_os = "freebsd"))]
pub fn tessera_keys_supported() -> bool { false }

/// Is tessera.ko loaded, with its `allow.tessera_backup` jail parameter?
#[cfg(target_os = "freebsd")]
pub fn tessera_backup_supported() -> bool {
    let name = c"security.jail.param.allow.tessera_backup";
    let mut len: libc::size_t = 0;
    // SAFETY: a size query; no output buffer is written.
    unsafe {
        libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len,
                           std::ptr::null(), 0) == 0
    }
}

#[cfg(not(target_os = "freebsd"))]
pub fn tessera_backup_supported() -> bool { false }

/// Is vmm.ko loaded, with its `allow.vmm` jail parameter?
#[cfg(target_os = "freebsd")]
pub fn vmm_supported() -> bool {
    let name = c"security.jail.param.allow.vmm";
    let mut len: libc::size_t = 0;
    // SAFETY: a size query; no output buffer is written.
    unsafe {
        libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len,
                           std::ptr::null(), 0) == 0
    }
}

#[cfg(not(target_os = "freebsd"))]
pub fn vmm_supported() -> bool { false }

/// Load vmm.ko unless it is loaded, then require its `allow.vmm` parameter.
/// The module is not in the kernel (std.atrium); the first jail granted
/// `allow.vmm` brings it in.
#[cfg(target_os = "freebsd")]
pub fn ensure_vmm_loaded() -> io::Result<()> {
    extern "C" { fn kldload(file: *const libc::c_char) -> libc::c_int; }
    if vmm_supported() {
        return Ok(());
    }
    // SAFETY: kldload reads one NUL-terminated string that outlives the call.
    let rc = unsafe { kldload(c"vmm".as_ptr()) };
    let load_err = (rc == -1).then(io::Error::last_os_error);
    if vmm_supported() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "allow.vmm requested but vmm.ko is not loaded{}",
        load_err.map(|e| format!(" (kldload vmm: {e})")).unwrap_or_default())))
}

#[cfg(not(target_os = "freebsd"))]
pub fn ensure_vmm_loaded() -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "allow.vmm needs FreeBSD's vmm.ko"))
}

/// `RLIMIT_CORE` = 0, soft and hard, for the calling (child) process.
pub fn disable_core_dumps() -> io::Result<()> {
    let rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: setrlimit reads one stack struct; no aliasing.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &rl) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Set or clear `persist` on a live jail (`jail_set(JAIL_UPDATE)`). Clearing
/// it on a jail with no processes removes the jail.
pub fn set_persist(jid: i32, persist: bool) -> io::Result<()> {
    let mut iob = IovBuilder::new();
    iob.add_i32("jid", jid);
    // Same integer form create_persistent_jail uses for "persist".
    iob.add_i32("persist", persist as i32);
    let mut errmsg = vec![0u8; 256];
    iob.add_buf("errmsg", &mut errmsg);
    iob.run(JAIL_UPDATE, &errmsg).map(|_| ())
}

/// Tear down a jail by jid. Idempotent at the wrapper level: ENOENT
/// (jid already gone) is folded to `Ok`. Other errors propagate.
pub fn remove_jail(jid: i32) -> io::Result<()> {
    // SAFETY: jail_remove takes only an integer. No memory aliasing.
    let rc = unsafe { jail_remove(jid) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if let Some(libc::ENOENT) = e.raw_os_error() {
            return Ok(());
        }
        return Err(e);
    }
    Ok(())
}

fn c_string(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("nul in string: {e}"))
    })
}

/// Get the peer UID for a connected unix socket. FreeBSD path uses
/// `getpeereid(3)` from libc. macOS host path (for `cargo test`)
/// returns 0; jaild only runs in production on FreeBSD.
#[cfg(target_os = "freebsd")]
pub fn getpeereid(fd: i32) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: caller passes an open socket fd; getpeereid only
    // writes the two out parameters. uid/gid are stack locals.
    let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(target_os = "freebsd"))]
pub fn getpeereid(_fd: i32) -> io::Result<u32> {
    Ok(0)
}

// ====================================================================
// V1a additions: pdfork, jail_attach (via JAIL_ATTACH flag), nmount,
// SCM_RIGHTS for procdesc fd hand-back.
// ====================================================================

/// Result of `pdfork`. In the parent, `pid > 0` and `procdesc_fd`
/// is the fd. In the child, `pid == 0` and `procdesc_fd == -1`.
pub struct PdforkOutcome {
    pub pid:          libc::pid_t,
    pub procdesc_fd:  libc::c_int,
}

/// `PD_NOWAITPID` from <sys/procdesc.h> (not yet in the libc crate).
#[cfg(target_os = "freebsd")]
const PD_NOWAITPID: libc::c_int = 0x0000_0004;

#[cfg(target_os = "freebsd")]
pub fn pdfork() -> io::Result<PdforkOutcome> {
    // ★★★ PD_NOWAITPID: THE PROCDESC HOLDER ALONE REAPS. jaild hands every
    // child's procdesc to its caller and never waitpid()s. Upstream
    // bcdb6ba94d08 ("processes: add zombie references", 2026-07-15, arrived
    // with the 2026-09 resync) made a pdfork child need BOTH its procdesc
    // closed AND its parent's waitpid() before it is reaped — unless forked
    // with PD_NOWAITPID. Without it every child jaild ever made stayed a
    // zombie parented to jaild, and each zombie held its jail in `dying`:
    // measured 100 zombies and 100 dying jails after one corpus run.
    // (libcasper adopted the same flag upstream, for the same reason.)
    //
    // ★ PD_CLOEXEC: the procdesc is jaild's until it is sent to the caller, and
    // must never be inherited by anything jaild forks in the meantime.
    let flags = libc::PD_CLOEXEC | PD_NOWAITPID;
    let mut fd: libc::c_int = -1;
    // SAFETY: pdfork writes to *fd in the parent, leaves it alone in the
    // child. fd lives on this stack frame.
    let mut pid = unsafe { libc::pdfork(&mut fd, flags) };
    if pid < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        // A kernel older than the zombie-reference change rejects the flag —
        // and on such a kernel closing the procdesc already reaps, so the
        // flag is not needed there.
        // SAFETY: `fd` lives on this stack frame and is written only by the parent on success.
        pid = unsafe { libc::pdfork(&mut fd, libc::PD_CLOEXEC) };
    }
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PdforkOutcome { pid, procdesc_fd: fd })
}

#[cfg(not(target_os = "freebsd"))]
pub fn pdfork() -> io::Result<PdforkOutcome> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "pdfork: FreeBSD only"))
}

/// Apply a JAIL_CREATE | JAIL_ATTACH inside the (pdfork-)child
/// process. Same iovec construction as `create_persistent_jail`,
/// just different flags + no `persist` field.
pub fn jail_create_and_attach(spec: &JailCreateSpec) -> io::Result<i32> {
    let mut iob = IovBuilder::new();
    iob.add_string("name", spec.name)?;
    iob.add_string("path", spec.path)?;
    iob.add_i32   ("children.max", spec.children_max);
    if spec.devfs_ruleset != 0 {
        iob.add_u32("devfs_ruleset", spec.devfs_ruleset);
    }
    iob.add_network(spec.ip4_addr, spec.ip4_inherit, spec.isolated)?;
    iob.add_host_identity(spec)?;
    iob.add_sysfil(spec)?;
    if spec.allow_mlock {
        // A jail boolean takes an int value (kern_jail.c copies sizeof(int)).
        iob.add_i32("allow.mlock", 1);
    }
    if spec.allow_tessera_keys && tessera_keys_supported() {
        // Registered by tessera.ko. Without the module there is no keyring
        // to allow, and jail_set would refuse the unknown parameter, so the
        // jail (arcad's) is made without it rather than not at all.
        iob.add_i32("allow.tessera_keys", 1);
    }
    if spec.allow_tessera_backup && tessera_backup_supported() {
        // Registered by tessera.ko with backups in it; without it there is
        // no node to allow, so horreumd's jail is made without the grant
        // and horreumd says it can't reach the kernel.
        iob.add_i32("allow.tessera_backup", 1);
    }
    if spec.allow_vmm {
        // Registered by vmm.ko. Unlike the keyring above, a jail asked to
        // run VMs is refused rather than made without the grant.
        ensure_vmm_loaded()?;
        iob.add_i32("allow.vmm", 1);
    }
    iob.add_allow_class(spec);
    let mut errmsg = vec![0u8; 256];
    iob.add_buf("errmsg", &mut errmsg);
    iob.run(JAIL_CREATE | JAIL_ATTACH, &errmsg)
}

/// Attach the calling process to an EXISTING jail by jid (`jail_attach(2)`).
/// Used by the ExecInJail child — no `jail_set`, so it can only join a jail
/// that already exists; the caller resolves `jid` via [`jail_id_by_name`]
/// and verifies the jail is jaild-created first.
#[cfg(target_os = "freebsd")]
pub fn jail_attach(jid: i32) -> io::Result<()> {
    // SAFETY: jail_attach is a leaf syscall taking the jid.
    let rc = unsafe { libc::jail_attach(jid) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(target_os = "freebsd"))]
pub fn jail_attach(_jid: i32) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "jail_attach: FreeBSD only"))
}

/// Allocate a pty pair sized to `cols`×`rows`. Returns `(master, slave)`.
/// jaild opens the pty in the PARENT (pre-pdfork) so it keeps the master to
/// hand back over SCM_RIGHTS while the child `login_tty`s the slave.
#[cfg(target_os = "freebsd")]
pub fn openpty_pair(cols: u16, rows: u16) -> io::Result<(i32, i32)> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let mut ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes the two fds; name=NULL, termp=NULL (defaults).
    // termp/winp are `*mut` on FreeBSD though openpty only reads winp.
    let rc = unsafe {
        libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws)
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((master, slave))
}
#[cfg(not(target_os = "freebsd"))]
pub fn openpty_pair(_cols: u16, _rows: u16) -> io::Result<(i32, i32)> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "openpty: FreeBSD only"))
}

/// Make `slave` the controlling terminal of the calling (child) process:
/// `setsid` + `TIOCSCTTY` + dup onto fd 0/1/2, then close the extra fd.
/// Async-signal-safe (a single libc call) — safe to call post-pdfork.
#[cfg(target_os = "freebsd")]
pub fn login_tty(slave: i32) -> io::Result<()> {
    // SAFETY: login_tty takes ownership of the slave fd in this process.
    let rc = unsafe { libc::login_tty(slave) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(target_os = "freebsd"))]
pub fn login_tty(_slave: i32) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "login_tty: FreeBSD only"))
}

/// Tiny builder for the iovec array `jail_set` consumes. Owns
/// the CStrings (so their pointers stay valid until `run`).
/// Conditional pairs are easier with this shape than with fixed
/// stack arrays — still all the action lives in one tight `unsafe`
/// block at the bottom.
struct IovBuilder {
    /* Holders so each CString outlives the syscall. */
    keys:   Vec<CString>,
    vals:   Vec<CString>,        // string values
    i32s:   Vec<i32>,            // i32 values
    u32s:   Vec<u32>,            // u32 values
    bufs:   Vec<Vec<u8>>,        // raw byte values (e.g. struct in_addr)
    /* For each entry, what kind of payload it has. The actual
     * iovec is built inside `run` from these arrays. */
    entries: Vec<Entry>,
}

enum Entry {
    /* Indexes into the holder vectors above. */
    KeyVal { key_idx: usize, val_idx: usize, kind: ValKind },
    KeyBuf { key_idx: usize, buf_ptr: *mut u8, buf_len: usize },
}

#[derive(Clone, Copy)]
enum ValKind { Str, I32, U32, Bytes }

impl IovBuilder {
    fn new() -> Self {
        Self {
            keys: Vec::with_capacity(8),
            vals: Vec::with_capacity(4),
            i32s: Vec::with_capacity(2),
            u32s: Vec::with_capacity(2),
            bufs: Vec::with_capacity(2),
            entries: Vec::with_capacity(8),
        }
    }

    fn add_string(&mut self, key: &str, val: &str) -> io::Result<()> {
        self.keys.push(c_string(key)?);
        self.vals.push(c_string(val)?);
        self.entries.push(Entry::KeyVal {
            key_idx: self.keys.len() - 1,
            val_idx: self.vals.len() - 1,
            kind:    ValKind::Str,
        });
        Ok(())
    }

    fn add_i32(&mut self, key: &str, val: i32) {
        self.keys.push(CString::new(key).expect("static key has nul?"));
        self.i32s.push(val);
        self.entries.push(Entry::KeyVal {
            key_idx: self.keys.len() - 1,
            val_idx: self.i32s.len() - 1,
            kind:    ValKind::I32,
        });
    }

    fn add_u32(&mut self, key: &str, val: u32) {
        self.keys.push(CString::new(key).expect("static key has nul?"));
        self.u32s.push(val);
        self.entries.push(Entry::KeyVal {
            key_idx: self.keys.len() - 1,
            val_idx: self.u32s.len() - 1,
            kind:    ValKind::U32,
        });
    }

    fn add_buf(&mut self, key: &str, buf: &mut [u8]) {
        self.keys.push(CString::new(key).expect("static key has nul?"));
        self.entries.push(Entry::KeyBuf {
            key_idx: self.keys.len() - 1,
            buf_ptr: buf.as_mut_ptr(),
            buf_len: buf.len(),
        });
    }

    /// Add a raw-bytes value (e.g. a `struct in_addr`).
    fn add_bytes(&mut self, key: &str, bytes: Vec<u8>) {
        self.keys.push(CString::new(key).expect("static key has nul?"));
        self.bufs.push(bytes);
        self.entries.push(Entry::KeyVal {
            key_idx: self.keys.len() - 1,
            val_idx: self.bufs.len() - 1,
            kind:    ValKind::Bytes,
        });
    }

    /// Add the network configuration to the iovec: `ip4=inherit`,
    /// `ip4=disable`, or `ip4.addr=<struct in_addr>`.
    fn add_network(&mut self, ip4_addr: Option<&str>, inherit: bool, isolated: bool) -> io::Result<()> {
        if isolated {
            /* `vnet=new`: JAIL_SYS_NEW = 1. Nothing is moved in, so the jail's
             * stack has only its own lo0 — no host interface or MAC to read. */
            self.add_i32("vnet", 1);
            return Ok(());
        }
        if inherit {
            /* `ip4=inherit`: JAIL_SYS_INHERIT = 2 (per <sys/jail.h>: DISABLE=0,
             * NEW=1, INHERIT=2). The jail shares the host's IPv4 addresses.
             * (NEW=1 would give an empty address set → binds fail.) */
            self.add_i32("ip4", 2);
            return Ok(());
        }
        match ip4_addr {
            None => {
                /* `ip4=disable` and `ip6=disable`. Value is the integer
                 * constant JAIL_SYS_DISABLE = 0 (per <sys/jail.h>). Both,
                 * so a netblind kernel hides the host's network too. */
                self.add_i32("ip4", 0);
                self.add_i32("ip6", 0);
                Ok(())
            }
            Some(addr) => {
                /* "ip4.addr" expects a struct in_addr (4 bytes
                 * in network byte order). Ipv4Addr::octets()
                 * returns exactly that. */
                let v4: std::net::Ipv4Addr = addr.parse().map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidInput,
                        format!("ip4.addr {addr:?}: {e}"))
                })?;
                self.add_bytes("ip4.addr", v4.octets().to_vec());
                Ok(())
            }
        }
    }

    fn run(&self, flags: i32, errmsg: &[u8]) -> io::Result<i32> {
        let mut iov: Vec<libc::iovec> = Vec::with_capacity(self.entries.len() * 2);
        for entry in &self.entries {
            match *entry {
                Entry::KeyVal { key_idx, val_idx, kind } => {
                    let k = &self.keys[key_idx];
                    iov.push(libc::iovec {
                        iov_base: k.as_ptr() as *mut _,
                        iov_len:  k.as_bytes_with_nul().len(),
                    });
                    match kind {
                        ValKind::Str => {
                            let v = &self.vals[val_idx];
                            iov.push(libc::iovec {
                                iov_base: v.as_ptr() as *mut _,
                                iov_len:  v.as_bytes_with_nul().len(),
                            });
                        }
                        ValKind::I32 => {
                            iov.push(libc::iovec {
                                iov_base: (&self.i32s[val_idx] as *const i32) as *mut _,
                                iov_len:  std::mem::size_of::<i32>(),
                            });
                        }
                        ValKind::U32 => {
                            iov.push(libc::iovec {
                                iov_base: (&self.u32s[val_idx] as *const u32) as *mut _,
                                iov_len:  std::mem::size_of::<u32>(),
                            });
                        }
                        ValKind::Bytes => {
                            let b = &self.bufs[val_idx];
                            iov.push(libc::iovec {
                                iov_base: b.as_ptr() as *mut _,
                                iov_len:  b.len(),
                            });
                        }
                    }
                }
                Entry::KeyBuf { key_idx, buf_ptr, buf_len } => {
                    let k = &self.keys[key_idx];
                    iov.push(libc::iovec {
                        iov_base: k.as_ptr() as *mut _,
                        iov_len:  k.as_bytes_with_nul().len(),
                    });
                    iov.push(libc::iovec {
                        iov_base: buf_ptr as *mut _,
                        iov_len:  buf_len,
                    });
                }
            }
        }
        // SAFETY: each iov_base points into a holder above (CString
        // / scalar / external buffer) that outlives this call.
        let jid = unsafe {
            jail_set(iov.as_mut_ptr(), iov.len() as u32, flags)
        };
        if jid < 0 {
            let trimmed_len = errmsg.iter().position(|&b| b == 0).unwrap_or(errmsg.len());
            let extra = String::from_utf8_lossy(&errmsg[..trimmed_len]).into_owned();
            return Err(io::Error::new(
                io::Error::last_os_error().kind(),
                format!("jail_set: {} (kernel: {extra})",
                    io::Error::last_os_error()),
            ));
        }
        Ok(jid)
    }
}

/// Apply one nullfs mount: `source` is the host path, `target`
/// is the destination (typically inside the jail's path).
/// `read_only` selects MNT_RDONLY.
#[cfg(target_os = "freebsd")]
pub fn nullfs_mount(source: &str, target: &str, read_only: bool, extra: MountFlags) -> io::Result<()> {
    let c_fstype = c_string("nullfs")?;
    let c_fspath = c_string(target)?;
    let c_target = c_string(source)?;

    let key_fstype = c_string("fstype")?;
    let key_fspath = c_string("fspath")?;
    let key_target = c_string("target")?;

    let mut iov: [libc::iovec; 6] = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len:  0,
    }; 6];

    // SAFETY: each iov_base points into a CString that outlives nmount.
    unsafe {
        iov[0].iov_base = key_fstype.as_ptr() as *mut _;
        iov[0].iov_len  = key_fstype.as_bytes_with_nul().len();
        iov[1].iov_base = c_fstype.as_ptr() as *mut _;
        iov[1].iov_len  = c_fstype.as_bytes_with_nul().len();

        iov[2].iov_base = key_fspath.as_ptr() as *mut _;
        iov[2].iov_len  = key_fspath.as_bytes_with_nul().len();
        iov[3].iov_base = c_fspath.as_ptr() as *mut _;
        iov[3].iov_len  = c_fspath.as_bytes_with_nul().len();

        iov[4].iov_base = key_target.as_ptr() as *mut _;
        iov[4].iov_len  = key_target.as_bytes_with_nul().len();
        iov[5].iov_base = c_target.as_ptr() as *mut _;
        iov[5].iov_len  = c_target.as_bytes_with_nul().len();

        let mut flags = if read_only { libc::MNT_RDONLY } else { 0 };
        if extra.nosuid { flags |= libc::MNT_NOSUID; }
        if extra.noexec { flags |= libc::MNT_NOEXEC; }
        let rc = libc::nmount(iov.as_mut_ptr(), iov.len() as u32, flags as i32);
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Apply a tmpfs mount of `size_mb` MiB at `target`. ★ Always sized: see
/// `MountKind::Tmpfs`.
#[cfg(target_os = "freebsd")]
pub fn tmpfs_mount(target: &str, size_mb: u64, owner: Option<crate::protocol::TmpfsOwner>, extra: MountFlags) -> io::Result<()> {
    let mut opts: Vec<(&str, String)> = vec![
        ("fstype", "tmpfs".into()),
        ("fspath", target.into()),
        ("size", format!("{size_mb}m")),
    ];
    if let Some(o) = owner {
        // tmpfs(4) takes the root's mode (octal) and owner as mount options.
        opts.push(("mode", format!("{:o}", o.mode)));
        opts.push(("uid", o.uid.to_string()));
        opts.push(("gid", o.gid.to_string()));
    }
    let strs: Vec<std::ffi::CString> = opts
        .iter()
        .flat_map(|(k, v)| [c_string(k), c_string(v)])
        .collect::<io::Result<_>>()?;
    let mut iov: Vec<libc::iovec> = strs
        .iter()
        .map(|c| libc::iovec { iov_base: c.as_ptr() as *mut _, iov_len: c.as_bytes_with_nul().len() })
        .collect();
    let mut flags = 0;
    if extra.nosuid { flags |= libc::MNT_NOSUID; }
    if extra.noexec { flags |= libc::MNT_NOEXEC; }
    // SAFETY: each iov_base points into a CString in `strs`, which outlives nmount.
    let rc = unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as u32, flags) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Mount a fresh devfs at `target` with `ruleset` applied — the per-jail device
/// view that closes the device-isolation half of the jail boundary (§9.1 KNOWN
/// GAP). Without this, a jail with `path != "/"` has no `/dev`; with it the jail
/// sees only the ruleset's nodes (e.g. the governor sees `/dev/pressure` + basics,
/// with the ruleset's perms). MUST only be called for jails whose root is NOT "/"
/// — mounting devfs at the host's own /dev would clobber it. devfs's `ruleset`
/// mount option takes the numeric ruleset id; if a kernel needs it applied
/// post-mount instead, follow with a `devfs -m <target> rule -s N applyset`.
#[cfg(target_os = "freebsd")]
pub fn devfs_mount(target: &str, ruleset: u32) -> io::Result<()> {
    let c_fstype  = c_string("devfs")?;
    let c_fspath  = c_string(target)?;
    let c_ruleset = c_string(&ruleset.to_string())?;

    let key_fstype  = c_string("fstype")?;
    let key_fspath  = c_string("fspath")?;
    let key_ruleset = c_string("ruleset")?;

    let mut iov: [libc::iovec; 6] = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len:  0,
    }; 6];

    // SAFETY: each iov_base points into a CString that outlives nmount.
    unsafe {
        iov[0].iov_base = key_fstype.as_ptr() as *mut _;
        iov[0].iov_len  = key_fstype.as_bytes_with_nul().len();
        iov[1].iov_base = c_fstype.as_ptr() as *mut _;
        iov[1].iov_len  = c_fstype.as_bytes_with_nul().len();

        iov[2].iov_base = key_fspath.as_ptr() as *mut _;
        iov[2].iov_len  = key_fspath.as_bytes_with_nul().len();
        iov[3].iov_base = c_fspath.as_ptr() as *mut _;
        iov[3].iov_len  = c_fspath.as_bytes_with_nul().len();

        iov[4].iov_base = key_ruleset.as_ptr() as *mut _;
        iov[4].iov_len  = key_ruleset.as_bytes_with_nul().len();
        iov[5].iov_base = c_ruleset.as_ptr() as *mut _;
        iov[5].iov_len  = c_ruleset.as_bytes_with_nul().len();

        let rc = libc::nmount(iov.as_mut_ptr(), iov.len() as u32, 0);
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Whether the kernel holds ruleset `id` WITH AT LEAST ONE RULE.
///
/// ★★★ Being listed is not enough. Mounting devfs with a ruleset number the
/// kernel has never been given SUCCEEDS: `devfs_ruleset_use` creates the
/// ruleset empty and takes a reference, so from then on it is listed — while
/// hiding nothing. Measured 2026-09-22: jails on unloaded rulesets 20/21/99 saw
/// all 64 host nodes (raw disks, mem/kmem, bpf) and a root process in one read
/// the host's disk. So the question is "does it have rules", which is what
/// `devfs rule -s N show` answers (DEVFSIO_RGETNEXT from rule 0: ENOENT for a
/// missing OR empty ruleset). Shelled rather than a raw ioctl because the ioctl
/// takes `struct devfs_rule`, whose layout would have to be mirrored exactly —
/// the same reason this module already shells `rctl` and `ifconfig`.
pub fn devfs_ruleset_has_rules(id: u32) -> io::Result<bool> {
    let out = std::process::Command::new("devfs")
        .args(["rule", "-s", &id.to_string(), "show"])
        .output()?;
    Ok(out.status.success() && !out.stdout.iter().all(|b| b.is_ascii_whitespace()))
}

/// Show one node in one devfs mount (`devfs -m MNT rule apply ...`): unhide
/// it, owned by `uid`, mode 0600. Applies to that mount alone, adds no rule
/// to any ruleset. `node` was validated against a pin's `grant_nodes`
/// (letters, digits and dots between them), so it is never a pattern.
/// A devfs symlink (`ugen0.2` -> `usb/0.2.0`) is only unhidden: its
/// target is granted on its own.
pub fn devfs_grant(mount: &str, node: &str, uid: u32) -> io::Result<()> {
    if !grant_name_ok(node) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let parts: Vec<&str> = node.split('/').collect();
    let link = std::fs::symlink_metadata(format!("/dev/{node}")).is_ok_and(|m| m.file_type().is_symlink());
    let uid = uid.to_string();
    // A node in a directory needs the directory itself shown (not what
    // else is in it: the rule names the directory entry only).
    let dir: Vec<(&str, &[&str])> = if parts.len() == 2 { vec![(parts[0], &["unhide"][..])] } else { vec![] };
    let node_actions: &[(&str, &[&str])] = &[(node, &["unhide"][..]), (node, &["user", uid.as_str()][..]), (node, &["mode", "0600"][..])];
    let node_actions = if link { &node_actions[..1] } else { node_actions };
    for &(path, action) in dir.iter().chain(node_actions) {
        let mut args: Vec<&str> = vec!["-m", mount, "rule", "apply", "path", path];
        args.extend_from_slice(action);
        let out = std::process::Command::new("devfs").args(&args).output()?;
        if !out.status.success() {
            return Err(io::Error::new(io::ErrorKind::Other,
                format!("devfs {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim())));
        }
    }
    Ok(())
}

/// Show a device class's nodes in one devfs mount (`devfs -m MOUNT rule
/// apply path PATTERN unhide`), no shell. The pattern is one of
/// [`crate::protocol::DeviceClass::pattern`]'s fixed strings.
pub fn devfs_unhide(mount: &str, class: crate::protocol::DeviceClass) -> io::Result<()> {
    let args = ["-m", mount, "rule", "apply", "path", class.pattern(), "unhide"];
    let out = std::process::Command::new("devfs").args(args).output()?;
    if !out.status.success() {
        return Err(io::Error::new(io::ErrorKind::Other,
            format!("devfs {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(())
}

/// `name` or `dir/name` (u2f(4) keys are /dev/u2f/N, USB devices
/// /dev/usb/B.A.E): letters, digits, and dots only between them.
pub fn grant_name_ok(node: &str) -> bool {
    let parts: Vec<&str> = node.split('/').collect();
    parts.len() <= 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
                && !p.starts_with('.')
                && !p.ends_with('.')
                && !p.contains("..")
        })
}

/// Mount fusefs at `target`, served over `fuse_fd` — an open `/dev/fuse`
/// in THIS process (the kernel looks the descriptor up in the caller's fd
/// table). The way mount_fusefs(8) does it, minus the fork: the mount returns
/// before the daemon answers FUSE_INIT, and file access waits for it.
/// `allow_other` because the mount is jaild's (root) and the readers are the
/// user's apps; `default_permissions` so the kernel checks the modes the
/// server reports (device-assignment.md §6.4). `nosuid` and `noexec`: nothing
/// a FUSE server serves runs here or gains privilege. `timeout=` pins how
/// long the kernel waits for any one answer before it fails the call with
/// `ETIMEDOUT`, so a server that stops answering (a compromised one
/// included) can't hold apps in the kernel (network-shares.md §4.4).
/// How long fusefs waits for a FUSE server's answer to one request.
pub const FUSE_ANSWER_TIMEOUT_SECS: u32 = 30;

#[cfg(target_os = "freebsd")]
pub fn fusefs_mount(target: &str, fuse_fd: i32, read_only: bool, fsname: &str) -> io::Result<()> {
    let opts: [(&str, Option<String>); 8] = [
        ("fstype", Some("fusefs".into())),
        ("fspath", Some(target.into())),
        ("from", Some("/dev/fuse".into())),
        ("fd", Some(fuse_fd.to_string())),
        ("fsname", Some(fsname.into())),
        ("allow_other", None),
        ("default_permissions", None),
        // fusefs reads it as "timeout=" (vfs_scanopt); its own default is
        // 60 s, clamped to 0..=600.
        ("timeout=", Some(FUSE_ANSWER_TIMEOUT_SECS.to_string())),
    ];
    let mut strs: Vec<CString> = Vec::new();
    for (k, v) in &opts {
        strs.push(c_string(k)?);
        if let Some(v) = v { strs.push(c_string(v)?); }
    }
    let mut iov: Vec<libc::iovec> = Vec::new();
    let mut it = strs.iter();
    for (_, v) in &opts {
        let k = it.next().expect("key");
        iov.push(libc::iovec { iov_base: k.as_ptr() as *mut _, iov_len: k.as_bytes_with_nul().len() });
        match v {
            Some(_) => {
                let c = it.next().expect("value");
                iov.push(libc::iovec { iov_base: c.as_ptr() as *mut _, iov_len: c.as_bytes_with_nul().len() });
            }
            // A flag option: present, no value (build_iovec(.., NULL, 0)).
            None => iov.push(libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }),
        }
    }
    let flags = if read_only { libc::MNT_RDONLY } else { 0 } | libc::MNT_NOSUID | libc::MNT_NOEXEC;
    // SAFETY: each non-null iov_base points into a CString in `strs`, which
    // outlives nmount.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as u32, flags as i32) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(target_os = "freebsd"))]
pub fn fusefs_mount(_t: &str, _fd: i32, _ro: bool, _fsname: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "nmount: FreeBSD only"))
}

/// Load a kernel module unless it is loaded already (`kldload -n`).
#[cfg(target_os = "freebsd")]
pub fn kld_ensure(name: &str) -> io::Result<()> {
    extern "C" {
        fn kldfind(file: *const libc::c_char) -> libc::c_int;
        fn kldload(file: *const libc::c_char) -> libc::c_int;
    }
    let c = c_string(name)?;
    // SAFETY: c is a valid NUL-terminated string.
    #[allow(unsafe_code)]
    unsafe {
        if kldfind(c.as_ptr()) >= 0 || kldload(c.as_ptr()) >= 0 {
            return Ok(());
        }
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EEXIST) { Ok(()) } else { Err(e) }
}
#[cfg(not(target_os = "freebsd"))]
pub fn kld_ensure(_name: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "kldload: FreeBSD only"))
}

/// Forced unmount, ignoring errors: a FUSE mount whose server is gone would
/// otherwise refuse a plain unmount while anything holds it open.
pub fn unmount_force_quiet(path: &str) {
    let _ = unmount_at(path, libc::MNT_FORCE);
}

/// Unmount what is mounted on `path` (the top mount there), found in the
/// mount table and named by its file-system id, never by looking `path` up.
/// A lookup crosses the mount and asks the file system for its root: a FUSE
/// server that is stopped, wedged or never answered FUSE_INIT holds that
/// lookup, and with it the daemon asking (network-shares.md §4.4). Not
/// mounted is EINVAL, as unmount(2) by path says it.
pub fn unmount_at(path: &str, flags: libc::c_int) -> io::Result<()> {
    #[cfg(target_os = "freebsd")]
    {
        let Some(id) = fsid_of(path) else { return Err(io::Error::from_raw_os_error(libc::EINVAL)) };
        let c = CString::new(format!("FSID:{}:{}", id[0], id[1])).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: c is a valid NUL-terminated fsid string.
        #[allow(unsafe_code)]
        let r = unsafe { libc::unmount(c.as_ptr(), flags | libc::MNT_BYFSID) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let c = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: c is a valid NUL-terminated path.
        #[allow(unsafe_code)]
        let r = unsafe { libc::unmount(c.as_ptr(), flags) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
}

/// One entry of the kernel's mount table.
#[derive(Debug, Clone)]
pub struct MountEntry {
    pub from: String,
    pub on: String,
    pub fstype: String,
    pub fsid: [i32; 2],
}

/// The kernel's mount table as it stands, in mount order (MNT_NOWAIT: no
/// file system is asked anything, so a wedged one can't hold the caller).
#[cfg(target_os = "freebsd")]
pub fn mount_table() -> Vec<MountEntry> {
    #[allow(unsafe_code)]
    // SAFETY: a null buffer only counts.
    let n = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if n <= 0 {
        return Vec::new();
    }
    let mut v: Vec<libc::statfs> = Vec::with_capacity(n as usize + 16);
    #[allow(unsafe_code)]
    // SAFETY: the buffer has room for capacity() entries.
    let got = unsafe { libc::getfsstat(v.as_mut_ptr(), (v.capacity() * std::mem::size_of::<libc::statfs>()) as libc::c_long, libc::MNT_NOWAIT) };
    if got <= 0 {
        return Vec::new();
    }
    #[allow(unsafe_code)]
    // SAFETY: the kernel filled `got` entries.
    unsafe { v.set_len(got as usize) };
    #[allow(unsafe_code)]
    let text = |b: &[libc::c_char]| -> String {
        // SAFETY: the kernel NUL-terminates these names.
        unsafe { std::ffi::CStr::from_ptr(b.as_ptr()) }.to_string_lossy().into_owned()
    };
    v.iter().map(|st| MountEntry {
        from: text(&st.f_mntfromname),
        on: text(&st.f_mntonname),
        fstype: text(&st.f_fstypename),
        #[allow(unsafe_code)]
        // SAFETY: fsid_t is two i32s.
        fsid: unsafe { std::mem::transmute_copy::<libc::fsid_t, [i32; 2]>(&st.f_fsid) },
    }).collect()
}

/// The type of the file system `f` is on and where it is mounted.
#[cfg(target_os = "freebsd")]
pub fn fs_of_fd(f: &impl std::os::fd::AsRawFd) -> Option<(String, String)> {
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    #[allow(unsafe_code)]
    // SAFETY: fstatfs fills the struct we pass for an fd this process owns.
    if unsafe { libc::fstatfs(f.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    #[allow(unsafe_code)]
    // SAFETY: filled above.
    let st = unsafe { st.assume_init() };
    #[allow(unsafe_code)]
    let text = |b: &[libc::c_char]| -> String {
        // SAFETY: the kernel NUL-terminates these names.
        unsafe { std::ffi::CStr::from_ptr(b.as_ptr()) }.to_string_lossy().into_owned()
    };
    Some((text(&st.f_fstypename), text(&st.f_mntonname)))
}

#[cfg(not(target_os = "freebsd"))]
pub fn fs_of_fd(_f: &impl std::os::fd::AsRawFd) -> Option<(String, String)> {
    None
}

/// The id of the top file system mounted on `path` (mount_table).
#[cfg(target_os = "freebsd")]
pub fn fsid_of(path: &str) -> Option<[i32; 2]> {
    let want = path.trim_end_matches('/');
    let want = if want.is_empty() { "/" } else { want };
    mount_table().into_iter().rev().find(|m| m.on == want).map(|m| m.fsid)
}

/// Put `fds` at 3, 4, … in the calling (child) process, without CLOEXEC, so
/// an exec'd program finds them there. Each is first copied to 64 and up, so
/// a source already sitting on one of the targets is never clobbered.
pub fn install_child_fds(fds: &[i32]) -> io::Result<()> {
    let mut high = Vec::with_capacity(fds.len());
    for &fd in fds {
        // SAFETY: fcntl on an fd this process owns.
        #[allow(unsafe_code)]
        let h = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 64) };
        if h < 0 { return Err(io::Error::last_os_error()); }
        high.push(h);
    }
    for (i, &h) in high.iter().enumerate() {
        // SAFETY: dup2 onto a fixed low slot; dup2 clears FD_CLOEXEC there.
        #[allow(unsafe_code)]
        let r = unsafe { libc::dup2(h, 3 + i as i32) };
        if r < 0 { return Err(io::Error::last_os_error()); }
    }
    Ok(())
}

/// Whether `fd` is a pipe (or FIFO) open for writing: ExecSpec::ready's
/// readiness descriptor.
pub fn is_write_pipe(fd: &impl std::os::fd::AsRawFd) -> io::Result<bool> {
    let fd = fd.as_raw_fd();
    // SAFETY: fstat into a zeroed stat and fcntl(F_GETFL) on a borrowed fd.
    #[allow(unsafe_code)]
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 { return Err(io::Error::last_os_error()); }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 { return Err(io::Error::last_os_error()); }
        Ok((st.st_mode & libc::S_IFMT) == libc::S_IFIFO && (fl & libc::O_ACCMODE) != libc::O_RDONLY)
    }
}

/// Send one descriptor over a Unix socket (SCM_RIGHTS), with one byte.
pub fn send_one_fd(sock: i32, fd: i32) -> io::Result<()> {
    #[allow(unsafe_code)]
    // SAFETY: a msghdr over a one-byte buffer and a control buffer sized by
    // CMSG_SPACE for one int, both alive for the call.
    unsafe {
        let mut byte = [0u8; 1];
        let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
        let space = libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as usize;
        let mut ctl = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctl.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), fd);
        if libc::sendmsg(sock, &msg, 0) != 1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receive the one descriptor [`send_one_fd`] sent (close-on-exec).
pub fn recv_one_fd(sock: i32) -> io::Result<i32> {
    atrium_fdpass::recv_fd(sock).map(std::os::fd::IntoRawFd::into_raw_fd)
}

/// Is `fd` a socket?
pub fn is_socket(fd: &impl std::os::fd::AsRawFd) -> bool {
    // SAFETY: fstat fills a zeroed stat for a descriptor we hold.
    #[allow(unsafe_code)]
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fstat(fd.as_raw_fd(), &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFSOCK
    }
}

/// Is `fd` a directory (`S_IFDIR`)? FreeBSD's `jail_set(JAIL_ATTACH)` refuses
/// (`chroot_refuse_vdir_fds`: `EPERM`) if the attaching process holds any open
/// directory descriptor, so directory extras must cross over a socketpair
/// after attach.
pub fn is_dir(fd: &impl std::os::fd::AsRawFd) -> bool {
    // SAFETY: fstat fills a zeroed stat for a descriptor we hold.
    #[allow(unsafe_code)]
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fstat(fd.as_raw_fd(), &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFDIR
    }
}

/// If `fd` is a listening AF_UNIX stream socket bound to a path, that path;
/// `None` for any other descriptor (ExecSpec::listen's check).
pub fn listening_unix_path(fd: &impl std::os::fd::AsRawFd) -> io::Result<Option<String>> {
    if !is_socket(fd) {
        return Ok(None);
    }
    let raw = fd.as_raw_fd();
    // SAFETY: getsockopt/getsockname fill buffers we own, sized as passed.
    #[allow(unsafe_code)]
    unsafe {
        let int_opt = |opt: libc::c_int| -> io::Result<libc::c_int> {
            let mut v: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            if libc::getsockopt(raw, libc::SOL_SOCKET, opt, (&mut v as *mut libc::c_int).cast(), &mut len) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(v)
        };
        if int_opt(libc::SO_TYPE)? != libc::SOCK_STREAM || int_opt(libc::SO_ACCEPTCONN)? == 0 {
            return Ok(None);
        }
        let mut sun: libc::sockaddr_un = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::getsockname(raw, (&mut sun as *mut libc::sockaddr_un).cast(), &mut len) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::c_int::from(sun.sun_family) != libc::AF_UNIX {
            return Ok(None);
        }
        let bytes: Vec<u8> = sun.sun_path.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }
}

/// Unmount, ignoring errors (cleanup after a failed create).
pub fn unmount_quiet(path: &str) {
    let _ = unmount_at(path, 0);
}

/// Set a string sysctl (root only; jaild runs as root on the host).
#[cfg(target_os = "freebsd")]
pub fn sysctl_set_string(name: &str, value: &str) -> io::Result<()> {
    let n = CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let v = CString::new(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let bytes = v.as_bytes_with_nul();
    // SAFETY: n and v are valid NUL-terminated strings that outlive the call.
    let r = unsafe {
        libc::sysctlbyname(n.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(),
            bytes.as_ptr() as *const libc::c_void, bytes.len())
    };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}
#[cfg(not(target_os = "freebsd"))]
pub fn sysctl_set_string(_name: &str, _value: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "sysctl: FreeBSD only"))
}

#[cfg(not(target_os = "freebsd"))]
pub fn nullfs_mount(_s: &str, _t: &str, _ro: bool, _extra: MountFlags) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "nmount: FreeBSD only"))
}
#[cfg(not(target_os = "freebsd"))]
pub fn tmpfs_mount(_t: &str, _size_mb: u64, _owner: Option<crate::protocol::TmpfsOwner>, _extra: MountFlags) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "nmount: FreeBSD only"))
}
#[cfg(not(target_os = "freebsd"))]
pub fn devfs_mount(_t: &str, _r: u32) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "nmount: FreeBSD only"))
}

/// Drop privileges to (gid, uid) in the calling process.
/// Order matters: setgid before setuid.
pub fn drop_privileges(uid: u32, gid: u32) -> io::Result<()> {
    drop_privileges_groups(uid, gid, &[])
}

/// [`drop_privileges`] with supplementary groups past `gid` (the validator
/// has bounded and checked them). The list becomes exactly `{gid} ∪ extra`,
/// and the drop verifies that set.
pub fn drop_privileges_groups(uid: u32, gid: u32, extra: &[u32]) -> io::Result<()> {
    // ★★★ `setgroups` FIRST — IT WAS MISSING, AND THIS IS THE TCB.
    //
    // jaild runs as root, whose supplementary groups are wheel(0) and
    // operator(5). `setgid` + `setuid` change the real/effective ids and leave
    // the supplementary list exactly as it was, so every process jaild ever
    // exec'd into a jail — every "dropped" service at uid 1001 or 50090 —
    // still carried wheel and operator. On FreeBSD `operator` owns the raw
    // disk devices; `wheel` gates su and a long tail of files. The
    // uid/gid fields looked dropped and the credential was not.
    //
    // Order is load-bearing: setgroups needs privilege, so it must precede
    // setuid, and setgid must too. The list is exactly {gid} ∪ extra, gid first — correct under
    // both the historical semantics (groups[0] is the egid) and FreeBSD 15+'s
    // (setgroups no longer touches the egid).
    //
    let mut groups: Vec<libc::gid_t> = vec![gid as libc::gid_t];
    groups.extend(extra.iter().filter(|&&g| g != gid).map(|&g| g as libc::gid_t));
    // SAFETY: leaf syscalls; `groups` outlives the `setgroups` call.
    unsafe {
        if libc::setgroups(groups.len() as libc::c_int, groups.as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::setgid(gid) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::setuid(uid) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    verify_dropped_groups(uid, gid, extra)
}

/// ★★ A PRIVILEGE DROP THAT DOES NOT CHECK ITSELF IS A PRIVILEGE DROP THAT
/// CAN BE WRONG FOREVER. The bug above survived precisely because nothing
/// looked at the result: the ids were right, so everything downstream
/// assumed the credential was.
///
/// So the drop is verified from the inside, and a failure is FATAL to the
/// exec — the child exits rather than running with anything left over. That
/// makes the check permanent defence, not a one-time audit: a future edit
/// that reorders these calls, or a platform whose setgroups behaves
/// differently, fails loudly at the first launch instead of silently at the
/// first compromise.
pub fn verify_dropped(uid: u32, gid: u32) -> io::Result<()> {
    verify_dropped_groups(uid, gid, &[])
}

/// [`verify_dropped`] for a drop that kept `extra` supplementary groups: the
/// list must be exactly `{gid} ∪ extra`, nothing missing and nothing more.
pub fn verify_dropped_groups(uid: u32, gid: u32, extra: &[u32]) -> io::Result<()> {
    let bad = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied,
        format!("privilege drop incomplete: {why}")));
    // SAFETY: getters with no side effects; the buffer is sized by the kernel's
    // own answer to the first call.
    unsafe {
        let (ru, eu) = (libc::getuid(), libc::geteuid());
        let (rg, eg) = (libc::getgid(), libc::getegid());
        if ru != uid || eu != uid { return bad(format!("uid real={ru} effective={eu}, want {uid}")) }
        if rg != gid || eg != gid { return bad(format!("gid real={rg} effective={eg}, want {gid}")) }

        let n = libc::getgroups(0, std::ptr::null_mut());
        if n < 0 { return Err(io::Error::last_os_error()) }
        let mut buf = vec![0 as libc::gid_t; n as usize];
        let n = libc::getgroups(n, buf.as_mut_ptr());
        if n < 0 { return Err(io::Error::last_os_error()) }
        let mut have: Vec<u32> = buf[..n as usize].iter().map(|&g| g as u32)
            .filter(|&g| g != gid).collect();
        have.sort_unstable();
        have.dedup();
        let mut want: Vec<u32> = extra.iter().copied().filter(|&g| g != gid).collect();
        want.sort_unstable();
        want.dedup();
        if have != want {
            return bad(format!("supplementary groups {have:?}, want exactly {want:?} past {gid}"));
        }

        // And root must not be regainable. If this succeeds, something above
        // left a saved-set id behind, and the whole drop was theatre.
        if uid != 0 && libc::setuid(0) == 0 {
            return bad("setuid(0) succeeded after the drop".into());
        }
    }
    Ok(())
}

/// Replace the current process image with `path`. `argv` and
/// `env` are owned `Vec<CString>`; their pointers are written into
/// arrays of `*const c_char` and the syscall is invoked. On
/// success, never returns.
pub fn execve(
    path: &str,
    argv: &[String],
    env:  &[(String, String)],
) -> io::Result<std::convert::Infallible> {
    let c_path  = c_string(path)?;
    let c_argv: Vec<CString> = argv.iter()
        .map(|s| c_string(s))
        .collect::<io::Result<_>>()?;
    let c_env: Vec<CString> = env.iter()
        .map(|(k, v)| c_string(&format!("{k}={v}")))
        .collect::<io::Result<_>>()?;

    let mut argv_ptrs: Vec<*const libc::c_char> =
        c_argv.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let mut env_ptrs: Vec<*const libc::c_char> =
        c_env.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    // SAFETY: argv_ptrs / env_ptrs are NULL-terminated and point
    // into c_argv / c_env CStrings that outlive the call. execve
    // either replaces the process or returns -1; on success it
    // never returns.
    unsafe {
        libc::execve(c_path.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
    }
    Err(io::Error::last_os_error())
}

/// Send a frame (length-prefixed body) over `socket_fd`, optionally
/// attaching one fd via SCM_RIGHTS. Single `sendmsg` so the body
/// and ancillary cmsg arrive atomically.
/// Send a framed body plus zero or more fds over SCM_RIGHTS in a single
/// control message. Used for ExecInJail's `[procdesc, pty_master]` pair;
/// the single-fd CreateJail path goes through
/// [`send_frame_with_optional_fd`].
pub fn send_frame_with_fds(socket_fd: i32, body: &[u8], fds: &[i32]) -> io::Result<()> {
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&(body.len() as u32).to_le_bytes());
    framed.extend_from_slice(body);

    let mut iov = libc::iovec {
        iov_base: framed.as_mut_ptr() as *mut _,
        iov_len:  framed.len(),
    };

    let fdbytes = std::mem::size_of_val(fds) as u32;
    // SAFETY: CMSG_SPACE is a libc inline; safe to invoke.
    let cmsg_space = if fds.is_empty() { 0 } else { unsafe { libc::CMSG_SPACE(fdbytes) } };
    let mut cmsg_buf: Vec<u8> = vec![0u8; cmsg_space as usize];

    let mut msg = libc::msghdr {
        msg_name:       std::ptr::null_mut(),
        msg_namelen:    0,
        msg_iov:        &mut iov,
        msg_iovlen:     1,
        msg_control:    std::ptr::null_mut(),
        msg_controllen: 0,
        msg_flags:      0,
    };

    if !fds.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr() as *mut _;
        msg.msg_controllen = cmsg_space as _;
        // SAFETY: cmsg_buf is sized for exactly fds.len() ints.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::new(io::ErrorKind::Other, "CMSG_FIRSTHDR null"));
            }
            (*cmsg).cmsg_len = libc::CMSG_LEN(fdbytes) as _;
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            let data = libc::CMSG_DATA(cmsg) as *mut libc::c_int;
            for (i, &fd) in fds.iter().enumerate() {
                data.add(i).write_unaligned(fd);
            }
        }
    }

    // SAFETY: msg fields initialised above; iov points into `framed`.
    let rc = unsafe { libc::sendmsg(socket_fd, &msg, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn send_frame_with_optional_fd(
    socket_fd: i32,
    body:      &[u8],
    fd:        Option<i32>,
) -> io::Result<()> {
    /* Build the framed payload (4-byte LE length + body). */
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&(body.len() as u32).to_le_bytes());
    framed.extend_from_slice(body);

    let mut iov = libc::iovec {
        iov_base: framed.as_mut_ptr() as *mut _,
        iov_len:  framed.len(),
    };

    // SAFETY: CMSG_SPACE is a libc macro/inline; safe to invoke.
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) };
    let mut cmsg_buf: Vec<u8> = vec![0u8; cmsg_space as usize];

    let mut msg = libc::msghdr {
        msg_name:        std::ptr::null_mut(),
        msg_namelen:     0,
        msg_iov:         &mut iov,
        msg_iovlen:      1,
        msg_control:     std::ptr::null_mut(),
        msg_controllen:  0,
        msg_flags:       0,
    };

    if let Some(fd_to_send) = fd {
        msg.msg_control    = cmsg_buf.as_mut_ptr() as *mut _;
        msg.msg_controllen = cmsg_space as _;
        // SAFETY: cmsg_buf is correctly sized for exactly one int.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::new(io::ErrorKind::Other, "CMSG_FIRSTHDR null"));
            }
            (*cmsg).cmsg_len   = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type  = libc::SCM_RIGHTS;
            let data = libc::CMSG_DATA(cmsg) as *mut libc::c_int;
            data.write_unaligned(fd_to_send);
        }
    }

    // SAFETY: msg fields were initialised above; iov points into
    // the local `framed` Vec which outlives sendmsg.
    let rc = unsafe { libc::sendmsg(socket_fd, &msg, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Close an fd (procdesc, etc.) in the caller. Used by the parent
/// after `send_with_fd` to release its reference.
pub fn close_fd(fd: i32) -> io::Result<()> {
    // SAFETY: caller passes an open fd; close is a leaf syscall.
    let rc = unsafe { libc::close(fd) };
    if rc < 0 { return Err(io::Error::last_os_error()); }
    Ok(())
}

/// `_exit(2)` — call from the pdfork-child after a failed mount
/// or jail_attach. Never returns.
pub fn child_exit(code: i32) -> ! {
    // SAFETY: _exit is the safest call there is; never returns.
    unsafe { libc::_exit(code); }
}

/// Make the caller's three descriptors this process's stdin/stdout/stderr.
///
/// ★ Two-step, because the received descriptors may themselves BE 0, 1 or 2:
/// jaild is daemonized, and a descriptor received into a freed low slot would
/// be clobbered by an earlier `dup2` in a one-step version (dup2(fd_a, 0)
/// overwriting a received stdout that happened to live at 0). So each is first
/// copied above 2, then placed. `dup2` clears close-on-exec on the target, so
/// 0/1/2 survive the execve while the received originals (close-on-exec from
/// receipt) do not. Async-signal-safe: fcntl/dup2/close only — for the
/// post-pdfork child.
pub fn install_child_stdio(fds: [libc::c_int; 3]) -> io::Result<()> {
    let mut high = [-1; 3];
    for i in 0..3 {
        // SAFETY: plain fd syscalls.
        let d = unsafe { libc::fcntl(fds[i], libc::F_DUPFD_CLOEXEC, 3) };
        if d < 0 { return Err(io::Error::last_os_error()) }
        high[i] = d;
    }
    for (i, d) in high.iter().enumerate() {
        // SAFETY: plain fd syscalls.
        if unsafe { libc::dup2(*d, i as libc::c_int) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: closes the temporary high fd (`>= 3`) duplicated onto stdio above.
        unsafe { libc::close(*d) };
    }
    Ok(())
}

/// Give the pdfork-child VALID stdin/stdout/stderr before it execve's the
/// service. jaild runs daemonized (its own fd 1/2 are closed), and the
/// child inherits those: a service that writes to stdout/stderr then dies
/// at startup — a Rust binary's first `println!`/`eprintln!` PANICS on the
/// EBADF and aborts with exit 101 (this is exactly what wedged the jailed
/// memoryd governor and would wedge every other Rust service the moment it
/// logged). stdin -> /dev/null; stdout+stderr -> `log_path` (a per-service
/// log, for operability) with a /dev/null fallback so the fds are ALWAYS
/// valid. Best-effort and async-signal-safe-ish: only open/dup2/close.
/// Call FIRST in the child (as root, before jail_attach) so the host log
/// path is reachable and the child's own diagnostics land somewhere.
pub fn redirect_child_stdio(log_path: &str) {
    use std::ffi::CString;
    let devnull = match CString::new("/dev/null") {
        Ok(c) => c,
        Err(_) => return,
    };
    // SAFETY: plain fd syscalls on CStrings that outlive the calls.
    unsafe {
        let nullfd = libc::open(devnull.as_ptr(), libc::O_RDWR);
        if nullfd >= 0 {
            libc::dup2(nullfd, 0);
        }
        let outfd = CString::new(log_path).ok()
            .map(|p| libc::open(
                p.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                0o644,
            ))
            .filter(|&fd| fd >= 0)
            .unwrap_or(nullfd);
        if outfd >= 0 {
            libc::dup2(outfd, 1);
            libc::dup2(outfd, 2);
        }
        if outfd != nullfd && outfd >= 0 {
            libc::close(outfd);
        }
        if nullfd > 2 {
            libc::close(nullfd);
        }
    }
}

// ====================================================================
// Memory-governor broker mechanism: signal a jail's processes (Reap)
// and set a jail's RCTL memoryuse cap (SetRctl). The caller (dispatch)
// has already confirmed the jid/name is one jaild itself created and
// that policy permits the action.
// ====================================================================

/// Conservative jail-name check for shellout safety: the rctl rule embeds the
/// name, so refuse anything outside `[A-Za-z0-9._-]` (Atrium jail names are
/// `app-org-...`-shaped). The caller's state lookup already restricts to
/// jaild-created names; this is belt-and-braces against metacharacter injection.
fn is_safe_jail_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.bytes().all(|b| b.is_ascii_alphanumeric()
            || b == b'.' || b == b'-' || b == b'_')
}

/// Signal every process in jail `jid` with `sig`. jail_attach(2) is one-way, so
/// we fork a child that attaches and `kill(-1, sig)`s (which, inside the jail,
/// reaches exactly that jail's processes — the kernel excludes the caller and
/// init). The parent waits for the child. This is how the governor's cascade
/// (SIGINFO -> SIGTERM -> SIGKILL) reaches a jailed app from outside its jail.
#[cfg(target_os = "freebsd")]
pub fn reap_jail(jid: i32, sig: i32) -> io::Result<()> {
    // SAFETY: fork(); the child calls only async-signal-safe libc functions
    // (jail_attach, kill, _exit) before exiting.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: async-signal-safe leaf syscall in the forked child; `jid` is a valid jail id.
        if unsafe { libc::jail_attach(jid) } != 0 {
            // SAFETY: async-signal-safe `_exit` on attach failure; never returns.
            unsafe { libc::_exit(127) };
        }
        // SAFETY: async-signal-safe `kill(-1, sig)` signals all processes inside the attached jail.
        let _ = unsafe { libc::kill(-1, sig) };
        // SAFETY: async-signal-safe `_exit` terminates the forked helper; never returns.
        unsafe { libc::_exit(0) };
    }
    let mut status: libc::c_int = 0;
    // SAFETY: waiting on our own child pid.
    if unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 127 {
        return Err(io::Error::new(io::ErrorKind::Other,
            format!("jail_attach({jid}) failed in reap child")));
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
pub fn reap_jail(_jid: i32, _sig: i32) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "reap_jail: FreeBSD only"))
}

/// The rctl(8) rules for `limits` on jail `name`, in the order they are added.
/// Pure, so the exact strings are pinned by tests rather than by a VM run.
///
/// - `memoryuse:sigkill=<n>M` — RSS can only be enforced by a kill (you cannot
///   fail a page fault); memfed keeps it at or above current RSS.
/// - `pcpu:deny=<n>` — `deny` on pcpu THROTTLES: racct deschedules the jail's
///   threads while it is over its share, and they run again after.
pub fn rctl_rules(name: &str, limits: &crate::protocol::RctlLimits) -> io::Result<Vec<String>> {
    if !is_safe_jail_name(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("jail name {name:?} contains unsafe characters")));
    }
    let mut v = vec![];
    if let Some(mb) = limits.memoryuse_mb { v.push(format!("jail:{name}:memoryuse:sigkill={mb}M")) }
    if let Some(p) = limits.pcpu { v.push(format!("jail:{name}:pcpu:deny={p}")) }
    if let Some(r) = limits.readbps { v.push(format!("jail:{name}:readbps:throttle={r}")) }
    if let Some(w) = limits.writebps { v.push(format!("jail:{name}:writebps:throttle={w}")) }
    if let Some(r) = limits.readiops { v.push(format!("jail:{name}:readiops:throttle={r}")) }
    if let Some(w) = limits.writeiops { v.push(format!("jail:{name}:writeiops:throttle={w}")) }
    Ok(v)
}

/// The commit limit of jail `name`: `swapuse:deny=<mb>M`. `swapuse` is charged
/// when a program asks for writable memory, so the request fails at the limit
/// (ENOMEM) instead of the program being killed up to a second later. It is
/// set once, when the jail is made, from the jail's permanent memory limit:
/// SetRctl and Game Mode move `memoryuse` only and leave this rule alone, and
/// `remove_jail_rctl` takes it out with the rest.
pub fn commit_rule(name: &str, mb: u64) -> io::Result<String> {
    if !is_safe_jail_name(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("jail name {name:?} contains unsafe characters")));
    }
    Ok(format!("jail:{name}:swapuse:deny={mb}M"))
}

/// Whether the kernel can enforce an rctl rule at all. ★ `kern.racct.enable`
/// is a LOADER TUNABLE: a machine that booted without it cannot be capped
/// until it reboots. Reported, never switched on underneath an operator.
pub fn racct_enabled() -> bool {
    std::process::Command::new("sysctl").arg("-n").arg("kern.racct.enable")
        .output().ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
        .unwrap_or(false)
}

/// Add each rule. ★ `rctl -a` does NOT replace a rule with the same subject,
/// resource and action but another amount: measured on 16-CURRENT, adding
/// memoryuse 4096M then 256M leaves BOTH, and the kernel enforces both. A
/// cap that must move goes through `set_jail_rctl`, which drops the
/// superseded rules. A shellout in the audited ifconfig style: rctl(8) is stable and the
/// rate is about one call per jail per federation tick.
pub fn add_rctl_rules(rules: &[String]) -> io::Result<()> {
    for rule in rules {
        let out = std::process::Command::new("rctl").arg("-a").arg(rule).output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(io::Error::new(io::ErrorKind::Other, format!("rctl -a {rule}: {}", stderr.trim())));
        }
    }
    Ok(())
}

/// Remove EVERY rule whose subject is jail `name`. ★ Rules are keyed by NAME
/// and a one-shot's name is reused by the next worker with that instance tag:
/// a rule left behind applies a stranger's cap to it, and rules otherwise
/// accumulate in the kernel with nothing to show for them. Idempotent: no
/// rule to remove is success.
pub fn remove_jail_rctl(name: &str) -> io::Result<()> {
    if !is_safe_jail_name(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("jail name {name:?} contains unsafe characters")));
    }
    let out = std::process::Command::new("rctl").arg("-r").arg(format!("jail:{name}")).output()?;
    // A filter that matches nothing is success: rctl exits 0, or (16-CURRENT)
    // fails with ESRCH, "No such process". A missing RACCT (no rule could
    // exist) is not a failure to remove either.
    if out.status.success() || !racct_enabled() { return Ok(()) }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if no_matching_rule(&stderr) { return Ok(()) }
    Err(io::Error::new(io::ErrorKind::Other, format!("rctl -r jail:{name}: {}", stderr.trim())))
}

/// Jail `name`'s resident memory in bytes, from `rctl -u jail:<name>`
/// (racct's `memoryuse`), or `None` where racct can't say.
pub fn jail_memory_use(name: &str) -> Option<u64> {
    if !is_safe_jail_name(name) { return None }
    let out = std::process::Command::new("rctl").arg("-u").arg(format!("jail:{name}")).output().ok()?;
    if !out.status.success() { return None }
    usage_field(&String::from_utf8_lossy(&out.stdout), "memoryuse")
}

/// The smallest `memoryuse` cap on jail `name`, in bytes: the one the
/// kernel enforces when several are set.
pub fn jail_memory_cap(name: &str) -> Option<u64> {
    if !is_safe_jail_name(name) { return None }
    let out = std::process::Command::new("rctl").arg(format!("jail:{name}")).output().ok()?;
    if !out.status.success() { return None }
    memory_cap_in(&String::from_utf8_lossy(&out.stdout), name)
}

/// `resource=amount` from `rctl -u` output (amounts in bytes, unscaled
/// without `-h`). Pure, so it is tested without a kernel.
pub fn usage_field(listing: &str, resource: &str) -> Option<u64> {
    listing.lines().map(str::trim).find_map(|l| l.strip_prefix(resource)?.strip_prefix('=')?.parse().ok())
}

/// The smallest `jail:<name>:memoryuse:<action>=<bytes>` amount in an
/// `rctl jail:<name>` listing. Pure, so it is tested without a kernel.
pub fn memory_cap_in(listing: &str, name: &str) -> Option<u64> {
    let head = format!("jail:{name}:memoryuse:");
    listing.lines().map(str::trim)
        .filter_map(|l| l.strip_prefix(&head)?.split_once('=')?.1.parse::<u64>().ok())
        .min()
}

/// rctl's answer when no rule matched the filter (ESRCH).
fn no_matching_rule(stderr: &str) -> bool {
    stderr.trim_end().ends_with("No such process")
}

/// Set jail `name`'s RCTL `memoryuse` cap (and, if given, its `pcpu` cap).
/// Requires `kern.racct.enable=1`.
///
/// ★★ REPLACES, not adds. memfed moves a jail's cap every tick, up as well as
/// down. Before this, each SetRctl added a rule beside the old ones (rctl
/// keeps one rule per AMOUNT), so a jail collected 4096M, 256M and 4085M and
/// the kernel enforced the smallest: once the federation tightened a jail it
/// could never loosen it again. Measured in the VM, 2026-11-04.
///
/// The new rule goes in FIRST and the superseded ones come out after it, so
/// the jail is never uncapped in between.
pub fn set_jail_rctl(name: &str, mb: u64, pcpu: Option<u32>) -> io::Result<()> {
    set_jail_rctl_limits(name, &crate::protocol::RctlLimits {
        memoryuse_mb: Some(mb),
        pcpu,
        ..Default::default()
    })
}

/// Set any subset of RCTL limits on jail `name` (`memoryuse`, `pcpu`, `readbps`,
/// `writebps`, `readiops`, `writeiops`), adding new rules FIRST and then removing
/// superseded rules for the specified resources so the jail is never uncapped.
pub fn set_jail_rctl_limits(name: &str, limits: &crate::protocol::RctlLimits) -> io::Result<()> {
    let rules = rctl_rules(name, limits)?;
    if rules.is_empty() {
        return Ok(());
    }
    add_rctl_rules(&rules)?;
    let out = std::process::Command::new("rctl").arg(format!("jail:{name}")).output()?;
    if !out.status.success() {
        return Err(io::Error::new(io::ErrorKind::Other,
            format!("rctl jail:{name}: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    for old in superseded_rules_for_limits(&String::from_utf8_lossy(&out.stdout), name, limits) {
        let o = std::process::Command::new("rctl").arg("-r").arg(&old).output()?;
        if !o.status.success() {
            return Err(io::Error::new(io::ErrorKind::Other,
                format!("rctl -r {old}: {}", String::from_utf8_lossy(&o.stderr).trim())));
        }
    }
    Ok(())
}

/// Restore stored permanent `ceilings` on jail `name` after a transient Game Mode
/// override ends/expires, removing ONLY transient rules for resources in `clear_if_none`
/// that have no permanent ceiling. Never deletes permanent `[resources]` rules.
pub fn restore_jail_rctl_limits(
    name: &str,
    ceilings: &crate::protocol::RctlLimits,
    clear_if_none: &crate::protocol::RctlLimits,
) -> io::Result<()> {
    if !is_safe_jail_name(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("jail name {name:?} contains unsafe characters")));
    }
    if !racct_enabled() {
        return Ok(());
    }
    let permanent_rules = rctl_rules(name, ceilings)?;
    if !permanent_rules.is_empty() {
        add_rctl_rules(&permanent_rules)?;
    }
    let out = std::process::Command::new("rctl").arg(format!("jail:{name}")).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if no_matching_rule(&stderr) {
            return Ok(());
        }
        return Err(io::Error::new(io::ErrorKind::Other,
            format!("rctl jail:{name}: {}", stderr.trim())));
    }
    for old in rules_to_remove_on_restore(&String::from_utf8_lossy(&out.stdout), name, ceilings, clear_if_none) {
        let o = std::process::Command::new("rctl").arg("-r").arg(&old).output()?;
        if !o.status.success() {
            let stderr = String::from_utf8_lossy(&o.stderr);
            if !no_matching_rule(&stderr) {
                return Err(io::Error::new(io::ErrorKind::Other,
                    format!("rctl -r {old}: {}", stderr.trim())));
            }
        }
    }
    Ok(())
}

/// The rules in `listing` (`rctl jail:<name>` output, amounts in bytes or
/// percent) that a new memoryuse `mb` / pcpu `pcpu` supersedes: same jail,
/// resource and action, another amount. Pure, so it is tested without a kernel.
pub fn superseded_rules(listing: &str, name: &str, mb: u64, pcpu: Option<u32>) -> Vec<String> {
    superseded_rules_for_limits(
        listing,
        name,
        &crate::protocol::RctlLimits {
            memoryuse_mb: Some(mb),
            pcpu,
            ..Default::default()
        },
    )
}

/// Pure helper returning rules superseded by `limits` (only for resources where
/// `limits` specifies `Some(...)`).
pub fn superseded_rules_for_limits(
    listing: &str,
    name: &str,
    limits: &crate::protocol::RctlLimits,
) -> Vec<String> {
    let checks = [
        (format!("jail:{name}:memoryuse:sigkill="), limits.memoryuse_mb.map(|mb| (mb * 1024 * 1024).to_string())),
        (format!("jail:{name}:pcpu:deny="), limits.pcpu.map(|p| p.to_string())),
        (format!("jail:{name}:readbps:throttle="), limits.readbps.map(|v| v.to_string())),
        (format!("jail:{name}:writebps:throttle="), limits.writebps.map(|v| v.to_string())),
        (format!("jail:{name}:readiops:throttle="), limits.readiops.map(|v| v.to_string())),
        (format!("jail:{name}:writeiops:throttle="), limits.writeiops.map(|v| v.to_string())),
    ];
    listing.lines().map(str::trim).filter_map(|l| {
        for (pfx, expected) in &checks {
            if let (Some(amt), Some(exp)) = (l.strip_prefix(pfx.as_str()), expected.as_ref()) {
                if amt != exp {
                    return Some(l.to_string());
                }
            }
        }
        None
    }).collect()
}

/// Pure helper returning rules to remove when restoring `ceilings`: keeps every
/// rule matching `ceilings`, drops superseded amounts, and drops transient rules
/// for resources in `clear_if_none` when `ceilings` has `None`.
pub fn rules_to_remove_on_restore(
    listing: &str,
    name: &str,
    ceilings: &crate::protocol::RctlLimits,
    clear_if_none: &crate::protocol::RctlLimits,
) -> Vec<String> {
    let specs = [
        (
            format!("jail:{name}:memoryuse:sigkill="),
            ceilings.memoryuse_mb.map(|mb| (mb * 1024 * 1024).to_string()),
            clear_if_none.memoryuse_mb.is_some(),
        ),
        (
            format!("jail:{name}:pcpu:deny="),
            ceilings.pcpu.map(|p| p.to_string()),
            clear_if_none.pcpu.is_some(),
        ),
        (
            format!("jail:{name}:readbps:throttle="),
            ceilings.readbps.map(|v| v.to_string()),
            clear_if_none.readbps.is_some(),
        ),
        (
            format!("jail:{name}:writebps:throttle="),
            ceilings.writebps.map(|v| v.to_string()),
            clear_if_none.writebps.is_some(),
        ),
        (
            format!("jail:{name}:readiops:throttle="),
            ceilings.readiops.map(|v| v.to_string()),
            clear_if_none.readiops.is_some(),
        ),
        (
            format!("jail:{name}:writeiops:throttle="),
            ceilings.writeiops.map(|v| v.to_string()),
            clear_if_none.writeiops.is_some(),
        ),
    ];
    listing.lines().map(str::trim).filter_map(|l| {
        for (pfx, ceil, clear) in &specs {
            if let Some(amt) = l.strip_prefix(pfx.as_str()) {
                match ceil {
                    Some(exp) if amt != exp => return Some(l.to_string()),
                    None if *clear => return Some(l.to_string()),
                    _ => {}
                }
            }
        }
        None
    }).collect()
}

// ====================================================================
// Network: lo0 alias add/remove via ifconfig(8) shellout.
//
// V0 uses Command shellout for simplicity. The alternative —
// SIOCAIFADDR via ioctl on a raw socket — is the kernel-direct path
// but requires more code. ifconfig(8) is stable, audited, and
// invoked exactly the way an operator would do it manually. The
// per-jail rate is ~1 invocation per launch, so process-spawn
// overhead is irrelevant.
// ====================================================================

/// Add a /32 alias on `lo0`. `addr` is in CIDR form
/// (e.g. "127.10.0.5/32"). Idempotent: an EEXIST result (alias
/// already present) is folded to Ok — happens during a relaunch
/// when the previous jail's alias wasn't cleaned up cleanly.
pub fn ifconfig_lo0_alias_add(addr: &str) -> io::Result<()> {
    /* Refuse args that aren't a clean CIDR string — defends
     * against shell-metacharacter injection through a malformed
     * policy / spec. The validator should already have caught
     * this; belt-and-braces. */
    if !is_safe_cidr(addr) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("addr {addr:?} contains unsafe characters")));
    }
    let out = std::process::Command::new("ifconfig")
        .args(["lo0", "inet", addr, "alias"])
        .output()?;
    if out.status.success() {
        return Ok(());
    }
    /* "file already exists" → EEXIST → idempotent. ifconfig
     * spelling: "ifconfig: ioctl SIOCAIFADDR: File exists" */
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("File exists") || stderr.contains("EEXIST") {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Other,
        format!("ifconfig lo0 inet {addr} alias: {stderr}")))
}

/// Remove a /32 alias from `lo0`. Idempotent: ENOENT (alias
/// already gone) is folded to Ok.
pub fn ifconfig_lo0_alias_del(addr: &str) -> io::Result<()> {
    if !is_safe_cidr(addr) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("addr {addr:?} contains unsafe characters")));
    }
    let out = std::process::Command::new("ifconfig")
        .args(["lo0", "inet", addr, "-alias"])
        .output()?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("Can't assign") || stderr.contains("does not exist") {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Other,
        format!("ifconfig lo0 inet {addr} -alias: {stderr}")))
}

/// Strip the "/<prefix>" suffix to yield a bare dotted-quad
/// suitable for jail_set's "ip4.addr" parameter. Input must be
/// CIDR-validated already.
pub fn strip_cidr_suffix(addr_with_cidr: &str) -> String {
    addr_with_cidr.split('/').next().unwrap_or(addr_with_cidr).to_string()
}

fn is_safe_cidr(s: &str) -> bool {
    /* Accept exactly digits, dots, and a single slash. No
     * shell metacharacters can sneak through. */
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'/')
        && s.matches('/').count() <= 1
}


#[cfg(test)]
mod privilege_drop_tests {
    #[test]
    fn a_moved_cap_supersedes_every_other_amount_and_nothing_else() {
        let listing = "jail:app-x--1:memoryuse:sigkill=4294967296\n\
                       jail:app-x--1:memoryuse:sigkill=268435456\n\
                       jail:app-x--1:pcpu:deny=100\n\
                       jail:app-x--10:memoryuse:sigkill=1048576\n";
        // Raising to 4085M drops both older memory rules, keeps pcpu (not asked)
        // and never touches app-x--10, whose name merely starts the same.
        assert_eq!(super::superseded_rules(listing, "app-x--1", 4085, None),
                   vec!["jail:app-x--1:memoryuse:sigkill=4294967296".to_string(),
                        "jail:app-x--1:memoryuse:sigkill=268435456".to_string()]);
        // Setting the amount already present keeps it; a new pcpu drops the old.
        assert_eq!(super::superseded_rules(listing, "app-x--1", 256, Some(50)),
                   vec!["jail:app-x--1:memoryuse:sigkill=4294967296".to_string(),
                        "jail:app-x--1:pcpu:deny=100".to_string()]);
    }

    /// The commit rule's exact text, and that moving or restoring `memoryuse`
    /// never lists it for removal.
    #[test]
    fn commit_rule_text_and_it_survives_a_moved_cap() {
        assert_eq!(commit_rule("app-x--1", 384).unwrap(), "jail:app-x--1:swapuse:deny=384M");
        assert!(commit_rule("a b", 1).is_err());
        let listing = "jail:app-x--1:memoryuse:sigkill=268435456\n\
                       jail:app-x--1:swapuse:deny=402653184\n";
        assert!(superseded_rules(listing, "app-x--1", 128, None)
            .iter().all(|r| !r.contains("swapuse")));
        let none = crate::protocol::RctlLimits::default();
        let all = crate::protocol::RctlLimits { memoryuse_mb: Some(1), pcpu: Some(1), readbps: Some(1),
            writebps: Some(1), readiops: Some(1), writeiops: Some(1) };
        assert!(rules_to_remove_on_restore(listing, "app-x--1", &none, &all)
            .iter().all(|r| !r.contains("swapuse")));
    }

    #[test]
    fn memory_use_and_cap_from_rctl_output() {
        let usage = "cputime=3\ndatasize=4096\nmemoryuse=73400320\nmemorylocked=0\n";
        assert_eq!(super::usage_field(usage, "memoryuse"), Some(73_400_320));
        assert_eq!(super::usage_field(usage, "memorylocked"), Some(0));
        assert_eq!(super::usage_field("memoryuseX=5\n", "memoryuse"), None, "a longer name is not this one");
        let rules = "jail:p-1:memoryuse:sigkill=1073741824\njail:p-1:pcpu:deny=50\n\
                     jail:p-1:memoryuse:sigkill=268435456\njail:p-10:memoryuse:sigkill=1\n";
        assert_eq!(super::memory_cap_in(rules, "p-1"), Some(268_435_456), "the smallest, and only this jail's");
        assert_eq!(super::memory_cap_in("", "p-1"), None);
    }

    #[test]
    fn rctl_no_matching_rule_is_esrch_only() {
        assert!(no_matching_rule("rctl: failed to remove rule 'jail:app-x--7': No such process\n"));
        assert!(!no_matching_rule("rctl: failed to remove rule 'jail:x': Operation not permitted"));
        assert!(!no_matching_rule(""));
    }

    #[test]
    fn rctl_rules_are_exactly_these_strings() {
        use crate::protocol::RctlLimits;
        let r = rctl_rules("app-org-x--7", &RctlLimits { memoryuse_mb: Some(512), pcpu: Some(150), ..Default::default() }).unwrap();
        assert_eq!(r, vec!["jail:app-org-x--7:memoryuse:sigkill=512M", "jail:app-org-x--7:pcpu:deny=150"]);
        assert!(rctl_rules("app-x--7", &RctlLimits::default()).unwrap().is_empty());
        assert_eq!(rctl_rules("a", &RctlLimits { memoryuse_mb: None, pcpu: Some(100), ..Default::default() }).unwrap(),
                   vec!["jail:a:pcpu:deny=100"]);
        let io_r = rctl_rules("a", &RctlLimits {
            memoryuse_mb: None,
            pcpu: None,
            readbps: Some(10_000_000),
            writebps: Some(5_000_000),
            readiops: Some(500),
            writeiops: Some(250),
        }).unwrap();
        assert_eq!(io_r, vec![
            "jail:a:readbps:throttle=10000000",
            "jail:a:writebps:throttle=5000000",
            "jail:a:readiops:throttle=500",
            "jail:a:writeiops:throttle=250",
        ]);
        // The name is spliced into a rule, so a metacharacter is refused.
        for bad in ["a;rm", "a:b", "a b", "", "a/b"] {
            assert!(rctl_rules(bad, &RctlLimits { memoryuse_mb: Some(1), ..Default::default() }).is_err(), "{bad}");
            assert!(remove_jail_rctl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn restore_preserves_permanent_ceilings_and_clears_only_transient_io() {
        let listing = "\
jail:system-fabrica-1:memoryuse:sigkill=4294967296\n\
jail:system-fabrica-1:pcpu:deny=400\n\
jail:system-fabrica-1:pcpu:deny=50\n\
jail:system-fabrica-1:writebps:throttle=1000000\n\
jail:system-fabrica-1:readbps:throttle=2000000\n";
        let ceilings = crate::protocol::RctlLimits {
            memoryuse_mb: Some(4096),
            pcpu: Some(400),
            ..Default::default()
        };
        let transient_touched = crate::protocol::RctlLimits {
            pcpu: Some(50),
            writebps: Some(1_000_000),
            readbps: Some(2_000_000),
            ..Default::default()
        };
        let rm = super::rules_to_remove_on_restore(listing, "system-fabrica-1", &ceilings, &transient_touched);
        assert_eq!(rm, vec![
            "jail:system-fabrica-1:pcpu:deny=50",
            "jail:system-fabrica-1:writebps:throttle=1000000",
            "jail:system-fabrica-1:readbps:throttle=2000000",
        ]);
        assert!(!rm.iter().any(|r| r.contains("memoryuse") || r.contains("pcpu:deny=400")));
    }

    use super::*;

    /// ★ The self-check must DETECT leftover supplementary groups — the exact
    /// residue the missing `setgroups` left behind (wheel and operator, measured
    /// on the VM). Exercised here without root by asking it to verify the test
    /// process's own credential: a normal user belongs to several groups, so
    /// the check must refuse. If this process happens to hold only its primary
    /// group, there is nothing to detect and the test says so rather than
    /// passing vacuously.
    #[test]
    fn the_self_check_refuses_a_credential_with_extra_groups() {
        // SAFETY: `getuid`/`getgid` are thread-safe, side-effect-free credential getters.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        // SAFETY: `getgroups(0, null)` queries the supplementary group count without writing.
        let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut buf = vec![0 as libc::gid_t; n.max(0) as usize];
        // SAFETY: `buf` has capacity for `n` `gid_t` elements as queried above.
        let n = unsafe { libc::getgroups(n, buf.as_mut_ptr()) };
        let extra = buf[..n.max(0) as usize].iter().filter(|&&g| g != gid).count();
        if extra == 0 {
            eprintln!("SKIPPED: this process holds only its primary group; nothing to detect");
            return;
        }
        let err = verify_dropped(uid, gid).expect_err(
            "a credential carrying extra supplementary groups must be refused");
        assert!(err.to_string().contains("supplementary groups"), "{err}");
    }

    /// And it must refuse a uid that does not match — the check is not only
    /// about groups.
    #[test]
    fn the_self_check_refuses_a_wrong_uid() {
        // SAFETY: `getuid`/`getgid` are thread-safe, side-effect-free credential getters.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let err = verify_dropped(uid.wrapping_add(1), gid)
            .expect_err("a mismatched uid must be refused");
        assert!(err.to_string().contains("uid"), "{err}");
    }

    /// The filter reaches the kernel through jail_set as jaild builds it,
    /// and reads back as the kernel holds it. Needs root and a kernel with
    /// sysfil (jail-sysfil.md); run in the VM with `--ignored`.
    #[cfg(target_os = "freebsd")]
    #[test]
    #[ignore]
    fn sysfil_reaches_the_kernel() {
        let f = jaild_policy::SysfilParams {
            mode:     2,
            syscalls: Some("_exit,getpid,read,write".into()),
            ioctls:   Some(String::new()),
            sockopts: None,
            families: Some("unix".into()),
        };
        let name = format!("jaild-sysfil-test-{}", std::process::id());
        let spec = JailCreateSpec {
            name: &name, path: "/", persist: 1, children_max: 0, devfs_ruleset: 0,
            ip4_addr: None, ip4_inherit: false, isolated: false, hostname: "sysfil-test",
            hostid: None, hostuuid: None, allow_mlock: false, allow_tessera_keys: false, allow_tessera_backup: false, allow_vmm: false, classed: false, allow_proc_debug: false,
            sysfil: Some(&f),
        };
        let jid = create_persistent_jail(&spec).expect("jail_set with sysfil").jid;
        let get = |p: &str| {
            let o = std::process::Command::new("jls")
                .args(["-j", &jid.to_string(), "-h", p]).output().unwrap();
            String::from_utf8(o.stdout).unwrap().lines().last().unwrap_or("").to_string()
        };
        let got = (get("sysfil.mode"), get("sysfil.syscalls"), get("sysfil.ioctls"),
                   get("sysfil.sockopts"), get("sysfil.families"));
        remove_jail(jid).unwrap();
        assert_eq!(got.0, "2");
        assert_eq!(got.1, "_exit,read,write,getpid", "kernel order: by syscall number");
        assert_eq!(got.2, "\"\"", "empty list: allows no ioctl");
        assert_eq!(got.3, "*", "not given: unrestricted");
        assert_eq!(got.4, "unix");
    }
}

#[cfg(test)]
mod grant_name_tests {
    #[test]
    fn grant_names_are_plain() {
        for ok in ["hidraw3", "u2f/0", "ugen0.2", "usb/0.2.0"] {
            assert!(super::grant_name_ok(ok), "{ok}");
        }
        for bad in ["", "/", "a/", "/a", "a/b/c", "..", "usb/..", "usb/0..2", ".a", "a.", "u2f/*", "a b", "a\0"] {
            assert!(!super::grant_name_ok(bad), "{bad:?}");
        }
    }
}

/// CLOCK_MONOTONIC in microseconds: one clock across processes and jails.
pub fn monotonic_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime writes the one timespec it is given.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

/// The login name and primary gid of account `uid`, from the password
/// database. `None` when there is no such account or the lookup fails.
pub fn account(uid: u32) -> Option<(String, u32)> {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: zeroed passwd is a valid out-parameter; getpwuid_r writes it and
    // points its strings into `buf`, which outlives every read below.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is to storage owned here, with its true length.
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc != 0 || out.is_null() || pw.pw_name.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r succeeded, so pw_name is a NUL-terminated string in `buf`.
    let name = unsafe { CStr::from_ptr(pw.pw_name) }.to_str().ok()?.to_string();
    Some((name, pw.pw_gid))
}

/// The name of group `gid`, from the group database. `None` when there is no
/// such group or the lookup fails.
pub fn group_name(gid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 16384];
    // SAFETY: as in `account`: a zeroed out-parameter and a buffer we own.
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::group = std::ptr::null_mut();
    // SAFETY: every pointer is to storage owned here, with its true length.
    let rc = unsafe { libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc != 0 || out.is_null() || gr.gr_name.is_null() {
        return None;
    }
    // SAFETY: getgrgid_r succeeded, so gr_name is a NUL-terminated string in `buf`.
    Some(unsafe { CStr::from_ptr(gr.gr_name) }.to_str().ok()?.to_string())
}

/// Take ownership of a descriptor a syscall wrapper here returned as a raw
/// number (pdfork's procdesc), so that dropping it closes it.
pub fn owned_fd(fd: i32) -> std::os::fd::OwnedFd {
    use std::os::fd::FromRawFd;
    // SAFETY: called only on a descriptor this process just received from
    // the kernel and has not handed to anything else.
    unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }
}

/// Give up ownership of a descriptor, for the reply that sends and closes it.
pub fn into_raw(fd: std::os::fd::OwnedFd) -> i32 {
    std::os::fd::IntoRawFd::into_raw_fd(fd)
}

/// A TCP socket listening on 127.0.0.1:`port` (0: any) in this process's
/// network stack: after `jail_attach`, the jail's.
#[cfg(target_os = "freebsd")]
pub fn listen_loopback(port: u16) -> io::Result<std::os::fd::OwnedFd> {
    // SAFETY: socket returns a new descriptor or -1.
    let s = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if s < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = owned_fd(s);
    let one: libc::c_int = 1;
    // SAFETY: an int option on our socket, with its true size.
    unsafe {
        libc::setsockopt(s, libc::SOL_SOCKET, libc::SO_REUSEADDR,
                         (&one as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t);
    }
    // SAFETY: an all-zero sockaddr_in is valid; every field used is set below.
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = port.to_be();
    sin.sin_addr.s_addr = u32::from_be_bytes([127, 0, 0, 1]).to_be();
    // SAFETY: `sin` is a sockaddr_in of the length given.
    if unsafe { libc::bind(s, (&sin as *const libc::sockaddr_in).cast(), sin.sin_len as libc::socklen_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: plain syscall on our socket.
    if unsafe { libc::listen(s, 64) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

#[cfg(not(target_os = "freebsd"))]
pub fn listen_loopback(_port: u16) -> io::Result<std::os::fd::OwnedFd> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "listen_loopback: FreeBSD only"))
}

/// Set the umask and enter `dir` in the post-drop child. A directory the
/// identity cannot enter is an error, never a silent `/`.
pub fn child_cwd_umask(dir: &str, mask: u32) -> io::Result<()> {
    let c = c_string(dir)?;
    // SAFETY: umask cannot fail; chdir reads a NUL-terminated path we own.
    unsafe {
        libc::umask(mask as libc::mode_t);
        if libc::chdir(c.as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Start a new session in the child, so the caller's terminal signals do not
/// reach the process.
pub fn setsid() {
    // SAFETY: setsid has no memory effects; failure (already a leader) is harmless.
    unsafe { libc::setsid(); }
}

/// Flags past read-only for a nullfs mount.
#[derive(Debug, Clone, Copy, Default)]
pub struct MountFlags {
    pub nosuid: bool,
    pub noexec: bool,
}

/// Enter `dir` in the post-drop child.
pub fn child_chdir(dir: &str) -> io::Result<()> {
    let c = c_string(dir)?;
    // SAFETY: chdir reads a NUL-terminated path we own.
    if unsafe { libc::chdir(c.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The access mode (`O_RDONLY`, `O_WRONLY`, `O_RDWR`) a descriptor was
/// opened with.
pub fn access_mode(fd: std::os::fd::RawFd) -> io::Result<i32> {
    // SAFETY: F_GETFL reads the status flags of `fd` and touches no memory.
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fl & libc::O_ACCMODE)
}
