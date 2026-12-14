//! `opifex` — Atrium's binary app installer for FreeBSD.

#![deny(clippy::undocumented_unsafe_blocks)]
//!
//! The pkg-style counterpart to `insula` (the ports/Homebrew-style
//! compile-from-source tool): opifex takes a *pre-built*, signed Insula bundle and
//! installs it into the Portcullis app tree that the jail launcher (`portcullisd`)
//! reads — `/var/lib/atrium/apps/<id>/`.
//!
//! It is jail-aware. A Portcullis jail's rootfs is ONLY the app tree (a nullfs+
//! unionfs of `apps/<id>` + an overlay) — there is no shared `/lib` mounted in. So
//! a dynamically-linked app must carry its own runtime. opifex walks the entry
//! binary's DT_NEEDED closure and copies those libraries plus the rtld into the
//! app tree at install time, making the bundle self-contained for its jail. (A
//! bundle that already ships its libs is fine too — those are copied first and
//! left alone, though they are still walked for their own dependencies.)
//!
//! ```text
//! opifex pack <bundle-dir> [--components <build.tsv>] [--sign <key.pem>]
//! opifex install <bundle-dir> [--allow-unsigned] [--root <dir>] [--sysroot <dir>]
//! opifex list                 [--root <dir>]
//! opifex uninstall <app-id>   [--root <dir>]
//! opifex rollback <app-id>    [--root <dir>]
//! ```
//! `pack` writes `content.index` and names it in `[bundle] content`, so the
//! manifest's signature covers every file; install then checks each file
//! (opifex.md §4.2). See `app.rs`.
//! `--root` is the Atrium state root (default `/var/lib/atrium`); apps install
//! under `<root>/apps/<id>/`, with the writable overlay at `<root>/overlays/<id>/`.
//!
//! `--sysroot` is where runtime libraries are READ FROM (default `/`, i.e. the
//! running system). It exists so opifex can run on a cross-build host: point it
//! at an extracted FreeBSD sysroot and a bundle can be installed without a target
//! machine. That is why the library closure is computed by parsing ELF DT_NEEDED
//! rather than by shelling out to `ldd(1)`, which only exists on the target and
//! only ever resolves against the running system.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod catalog;
mod token;

use opifex::{app, layer, runtime::resolve_runtime};

const DEFAULT_ROOT: &str = "/var/lib/atrium";
/// Where runtime libraries are read from. "/" = the running system (the native,
/// on-target case). Point it at an extracted FreeBSD sysroot to install from a
/// cross-build host.
const DEFAULT_SYSROOT: &str = "/";
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
        return ExitCode::from(2);
    }
    let res = match args[1].as_str() {
        "pack"      => cmd_pack(&args[2..]),
        "archive"   => (|| {
            let (d, o) = (args.get(2).ok_or("archive <packed-dir> <out.insula>")?, args.get(3).ok_or("archive <packed-dir> <out.insula>")?);
            let b = opifex::archive::pack(Path::new(d))?;
            std::fs::write(o, &b).map_err(|e| format!("{o}: {e}"))?;
            println!("opifex: {o}: {} bytes", b.len());
            Ok(())
        })(),
        // The publishing pipeline unpacks a release to check it (not sandboxed:
        // opifexd uses opifex-check for that).
        "unarchive" => (|| {
            let (a, d) = (args.get(2).ok_or("unarchive <file.insula> <new-dir>")?, args.get(3).ok_or("unarchive <file.insula> <new-dir>")?);
            let f = std::fs::File::open(a).map_err(|e| format!("{a}: {e}"))?;
            let size = f.metadata().map_err(|e| e.to_string())?.len();
            std::fs::create_dir(d).map_err(|e| format!("{d}: {e}"))?;
            let n = opifex::archive::unpack(f, size, Path::new(d))?;
            println!("opifex: {d}: {n} bytes unpacked");
            Ok(())
        })(),
        "install"   => cmd_install(&args[2..]),
        "rollback"  => cmd_rollback(&args[2..]),
        "list"      => cmd_list(&args[2..]),
        "uninstall" => cmd_uninstall(&args[2..]),
        "layer"     => cmd_layer(&args[2..]),
        "runtime" | "font" | "driver" | "firmware" => cmd_pack_kind(&args[1], &args[2..]),
        "driver-for" => driver_for(&args[2..]),
        "update-all" => update_all(),
        "catalog"   => catalog::cmd(&args[2..]),
        "token"     => token::cmd(&args[2..]),
        "sign"      => cmd_sign(&args[2..]),
        "source"    => cmd_source(&args[2..]),
        "cas-pack"  => cmd_cas_pack(&args[2..]),
        "component-users" | "components" | "app-updates" | "describe" | "search" | "installed" | "get" | "sync" | "remove" | "side-load"
        | "updates" | "update-care" | "tick" | "refresh-base" | "catalogs" | "follow" | "unfollow"
        | "klp-list" | "klp-apply" | "stage-os" | "os-list" | "os-apply" => ask_daemon(&args[1..]),
        "help" | "-h" | "--help" => { usage(); Ok(()) }
        other => { eprintln!("opifex: unknown command: {other}"); usage(); return ExitCode::from(2); }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("opifex: {e}"); ExitCode::FAILURE }
    }
}

fn usage() {
    eprintln!(
        "Usage: opifex <command> [args]\n\n\
         Commands:\n  \
           pack <bundle-dir> [--components <build.tsv>] [--sign <key.pem>]\n      \
             Index every file, name the index in atrium.toml, sign it.\n  \
           archive <packed-dir> <out.insula>   Write the .insula archive (INSB v2).\n  \
           cas-pack <input> --index-out <path> --store-dir <dir> [--encoding raw|deflate]\n      \
             Chunk a file or .insula archive into a static CAS store and write its .casidx.\n  \
           unarchive <file.insula> <new-dir>   Unpack one (the publishing pipeline; not sandboxed).\n  \
           install <bundle-dir> [--allow-unsigned] [--root <dir>] [--sysroot <dir>]\n      \
             Install a pre-built signed bundle into the Portcullis app tree.\n  \
           rollback <app-id> [--root <dir>]    Swap back to the version before the last install.\n  \
           list [--root <dir>]                 Show installed apps.\n  \
           uninstall <app-id> [--root <dir>]   Remove an app + its overlay.\n  \
           layer pack <tree> --manifest <toml> [--sign <key.pem>]\n  \
           layer install <dir> [--root <dir>] [--keys <dir>] [--arch <a>] [--allow-unsigned]\n  \
           layer list [--root <dir>]\n  \
           layer remove <name@version> [--root <dir>]\n      \
             Toolchain layers (dev-tools-plan.md M3), signed by the platform key.\n  \
           catalog root-new <cat> --name <n> --root <key>… --catalog <key> [--platform <key>] [--threshold 2] [--next yes [--retire-at <entry>]]\n  \
           catalog verify-root <cat> --sha256 <approved-root-digest>\n  \
           catalog root-sign <cat> --key <key> [--pub <pem>]\n  \
           catalog add <cat> <pkg-dir> --arch <a> --archive <file> --url <https://...> [--source <provenance.toml>]\n  \
           catalog klp-add <cat> --id <id> --arch <a> (--ko <k.klp.ko> --sig <k.sig> [--archive <out.insula>] | --archive <file.insula>) --url <https://...>\n  \
           catalog os-add <cat> --id <id> --arch <a> --bundle-dir <dir> --manifest <path> --sig <path> --bundle-archive <out.insula> --bundle-url <https://...> [--rootfs-cas-index <path> --rootfs-cas-url <https://...>]\n  \
           catalog yank <cat> <id> <version> --reason <text> --key <pem> [--pub <pem>]\n  \
           catalog head <cat> --key <catalog.pem> [--days 14]\n  \
           catalog sync <state> --from <cat> [--root <root.toml>]\n  \
           catalog list <state>\n      \
             The signed catalog (opifex.md §6): publish into a folder, check a copy.\n  \
           catalog init <cat> --name <n> --keys <key-dir> [--roots 3] [--threshold 2] [--years 5]\n  \
           catalog register <cat> --name <n> --domain <d> --key <pub.pem> --sign <key.pem>\n  \
           catalog publisher <cat> rotate|scope|recover --id <pub:…> [--key <pub.pem>] --sign <pem>…\n  \
           catalog publishers <cat> | catalog publish <cat> --key <catalog.pem>\n      \
             A catalog of your own (§6.5): apps only, under domains its publishers prove.\n  \
           sign <dir>… --key <key> [--expect <list>] | sign --list <dir>…\n      \
             Sign packed manifests built elsewhere; --expect: only if a second build matches.\n  \
           source <id> (--source-dir <dir> | --fetch-cmd <bin> | --fetch-dir <dir>) --out <dir> [--state <dir>] [--arch <a>] [--version <ver>] [--vendor-dir <dir> | --vendor-archive <tar>] [--dev-tag <tag>] [--enforce-license] [--keep-work] [--jail [--jaild-socket <path>]] [--fabrica <path>] [--install [--root <dir>] [--sysroot <dir>] [--dev-key <pem>]]\n      \
             Rebuild a catalog release from its signed source provenance via fabrica (opifex.md §10.5).\n  \
           catalog sign-advisory <body.json> <out> --key <issuer-key>\n  \
           catalog sign-advisories <snapshot.json> <out> --key <catalog-key>\n  \
           token list --module <pkcs11 lib> | token pub <key file>\n  \
           token ref --module <lib> --serial <s> --id <hex> --out <key file> [--pub <pem>]\n      \
             Keys on hardware tokens (YubiKey PIV): a key file names one; any --key/--sign takes it.\n  \
           token agent [--comment <c>] --out <key file> [--pub <pem>]\n      \
             A P-256 key in Arca, through the SSH agent (arca-ssh new --p256); signs like a PEM.\n\n\
         Through opifexd (OPIFEX_SOCKET, default /atrium/sockets/opifex/opifex.sock):\n  \
           describe <id> | search <text> | installed | app-updates [after-id]\n  \
           component-users <project> [after-id]   list apps containing a component\n  \
           components <id> [offset revision]   page through installed component and base records\n  \
           get <id>            install the newest catalog release (root)\n  \
           side-load <path>    install a bundle folder or .insula file (root)\n  \
           remove <id> | sync [https://… | <catalog-dir>]   (root; no argument: the network)\n  \
           updates             what is waiting, and why\n  \
           klp-list            list verified boot-key-signed KLP live-patch catalog releases\n  \
           klp-apply [<id>]    download, verify, stage, and apply pending KLP patch(es) (root)\n  \
           stage-os --bundle-dir <dir> --manifest <path> --sig <path> [--rootfs-image <path> | --rootfs-chunks-dir <dir> | --rootfs-cas-url <https://...> | (--rootfs-cas-index <path> --rootfs-cas-store <dir>)] [--rootfs-seed <path>] [--slot-a-root <dev> --slot-b-root <dev>] [--reason <text>]   stage verified lockstep OS bundle into inactive A/B slot (root)\n  \
           os-list             list verified boot-key-signed OS catalog releases\n  \
           os-apply [<rel>] [--release <rel>] [--slot-a-root <dev> --slot-b-root <dev>]   stage OS release from Atrium catalog (root)\n  \
           update-care <id> notify|auto   wait for me / the publisher's timing\n  \
           tick                the daily round now (root)\n  \
           refresh-base        give every app the base's current rtld and libraries (root; after a base update)\n  \
           update-all          apply every waiting update (root)\n  \
           catalogs            the catalogs followed: the Atrium one and those people added\n  \
           follow <https://…> [<root sha256> [--everyone]]   show, then follow, a catalog (root)\n  \
           unfollow <slug>     stop following one; its apps stay, their updates stop\n\n\
         font|driver|firmware|runtime pack <tree> --manifest <atrium.toml> [--sign <key.pem>]   (opifex.md §8)\n  \
           driver-for usb <vvvv:pppp> [<cc/ss/pp>] | hid <page>   look a device up in the synced catalog\n\n\
         --root:    Atrium state root, installed INTO (default {DEFAULT_ROOT}).\n\
         --sysroot: where runtime libs are READ FROM (default {DEFAULT_SYSROOT});\n      \
           point at a FreeBSD sysroot to install from a cross-build host."
    );
}

/// Pull `--root <dir>` and `--sysroot <dir>` (leaving positionals) out of an arg
/// slice. `--sysroot` is where runtime libraries are read FROM; `--root` is the
/// Atrium state root they are installed INTO. They are independent: installing
/// into a mounted target root while reading libs from a cross sysroot is valid.
fn take_root(args: &[String]) -> (PathBuf, PathBuf, Vec<String>) {
    let mut root = PathBuf::from(DEFAULT_ROOT);
    let mut sysroot = PathBuf::from(DEFAULT_SYSROOT);
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--root" => { if let Some(v) = it.next() { root = PathBuf::from(v); } }
            "--sysroot" => { if let Some(v) = it.next() { sysroot = PathBuf::from(v); } }
            _ => rest.push(a.clone()),
        }
    }
    (root, sysroot, rest)
}

fn cmd_pack(args: &[String]) -> Result<(), String> {
    let mut tree = None;
    let mut sign = None;
    let mut inputs = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--components" => inputs = Some(Path::new(it.next().ok_or("--components needs a build inventory")?)),
            "--sign" => sign = Some(it.next().ok_or("--sign needs a key file")?.clone()),
            o if o.starts_with("--") => return Err(format!("pack: unknown flag {o}")),
            o => tree = Some(o.to_string()),
        }
    }
    let tree = tree.ok_or("pack: missing <bundle-dir>")?;
    let key = match sign {
        Some(k) => {
            portcullis_token::install();
            Some(std::fs::read_to_string(&k).map_err(|e| format!("{k}: {e}"))?)
        }
        None => None,
    };
    let m = app::pack_with_components(Path::new(&tree), key.as_deref(), inputs)?;
    println!("opifex: packed {} ({}){}", m.app.id,
             m.bundle.as_ref().and_then(|b| b.content.clone()).unwrap_or_default(),
             if key.is_some() { ", signed" } else { ", NOT signed" });
    Ok(())
}

/// `opifex sign`: see `opifex::sign`.
fn cmd_sign(args: &[String]) -> Result<(), String> {
    let (mut key, mut expect, mut list, mut dirs) = (None::<String>, None::<String>, false, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--key" => key = Some(it.next().ok_or("--key needs a key file")?.clone()),
            "--expect" => expect = Some(it.next().ok_or("--expect needs a file")?.clone()),
            "--list" => list = true,
            o if o.starts_with("--") => return Err(format!("sign: unknown flag {o}")),
            o => dirs.push(Path::new(o).to_path_buf()),
        }
    }
    if dirs.is_empty() {
        return Err("sign --list <dir>… | sign <dir>… --key <key> [--expect <list>]".into());
    }
    if list {
        for d in &dirs {
            println!("{}", opifex::sign::read(d)?.line());
        }
        return Ok(());
    }
    let k = key.ok_or("sign: --key <key file> (a PEM or a token key file)")?;
    portcullis_token::install();
    let key = std::fs::read_to_string(&k).map_err(|e| format!("{k}: {e}"))?;
    let want = match expect {
        Some(f) => Some(opifex::sign::expected(&std::fs::read_to_string(&f).map_err(|e| format!("{f}: {e}"))?)?),
        None => None,
    };
    let refs: Vec<&Path> = dirs.iter().map(|d| d.as_path()).collect();
    for p in opifex::sign::sign(&refs, &key, want.as_deref())? {
        println!("opifex: signed {} {} ({})", p.id, p.version, p.content);
    }
    Ok(())
}

/// Bootstrap installs and daemon activations share the same writer lock.
fn legacy_lock(root: &Path) -> Result<std::fs::File, String> {
    let lock = portcullis_mounts::revision_lock(root, true).map_err(|e| e.to_string())?;
    let state = std::env::var_os("OPIFEX_STATE").map(PathBuf::from)
        .or_else(|| (root == Path::new(DEFAULT_ROOT)).then(|| PathBuf::from(portcullis_trust::OPIFEX_STATE)));
    if let Some(dir) = state {
        if dir.join(opifex::revision::JOURNAL).try_exists().map_err(|e| e.to_string())? {
            return Err("package activation pending recovery by opifexd".into());
        }
    }
    Ok(lock)
}

fn cmd_install(args: &[String]) -> Result<(), String> {
    let (root, sysroot, rest) = take_root(args);
    let mut allow_unsigned = false;
    let mut src: Option<&str> = None;
    for a in &rest {
        match a.as_str() {
            "--allow-unsigned" => allow_unsigned = true,
            other if other.starts_with("--") => return Err(format!("install: unknown flag '{other}'")),
            other => src = Some(other),
        }
    }
    let bundle = PathBuf::from(src.ok_or("install: missing <bundle-dir>")?);

    if root == Path::new(DEFAULT_ROOT) && !allow_unsigned && (Path::new(opifex::proto::SOCKET).exists() || std::env::var_os("OPIFEX_SOCKET").is_some()) {
        let path = bundle.canonicalize().map_err(|e| e.to_string())?;
        return ask_daemon(&["side-load".into(), path.to_str().ok_or("invalid bundle path")?.into()]);
    }

    let _switch = legacy_lock(&root)?;
    // 1–2. Manifest, trust gate (the same one portcullisd applies at launch),
    //      and every file against the signed content index, into staging.
    let trust = portcullis_trust::Trust::load();
    let opts = app::Opts {
        root: &root,
        trust: &trust,
        allow_unsigned,
        require_content: app::require_content(Path::new(portcullis_trust::TRUST_CONFIG)),
        catalog_key: None,
    };
    let (manifest, stage) = app::stage(&bundle, &opts)?;
    if !manifest.shared_runtimes.is_empty() {
        std::fs::remove_dir_all(&stage).map_err(|e| e.to_string())?;
        return Err("shared runtime installation requires opifexd".into());
    }
    let id = manifest.app.id.clone();
    if manifest.bundle.as_ref().and_then(|b|b.renderer.as_ref()).is_some() {
        std::fs::remove_dir_all(&stage).map_err(|e|e.to_string())?;
        return Err("renderer dependencies require the opifexd revision journal; use opifex side-load".into());
    }
    if root.join("apps").join(&id).join(opifex::revision::MARKER).try_exists().map_err(|e| e.to_string())? {
        std::fs::remove_dir_all(&stage).map_err(|e| e.to_string())?;
        return Err("this app is managed by opifexd; use opifex side-load".into());
    }
    let entry = manifest.entry();

    // 3. Make it self-contained for its jail: resolve every program's lib closure +
    //    the rtld into the tree (the jail rootfs has no shared /lib). Bring-up
    //    exception for side-loads (atrium-bundle-format.md); catalog packages
    //    will have to ship their closure.
    let entry_path = stage.join(entry);
    let added = entry_path.exists()
        .then(|| resolve_runtime(&entry_path, &stage, &sysroot))
        .unwrap_or_else(|| Err(format!("manifest entry {entry:?} not found in bundle")));
    let added = match added {
        Ok(n) => n,
        Err(e) => { let _ = std::fs::remove_dir_all(&stage); return Err(e); }
    };

    // 4. Swap it in; the previous version is kept for `opifex rollback`.
    let dest = app::commit(&root, &id, &stage)?;
    println!("opifex: installed {id} -> {}", dest.display());
    println!("opifex:   entry {entry}, {added} runtime file(s) resolved into the app tree");
    Ok(())
}

fn ask_daemon(args: &[String]) -> Result<(), String> {
    use opifex::proto::{Request, Response};

    let arg = |i: usize| args.get(i).cloned().ok_or_else(|| format!("{}: missing argument", args[0]));
    let req = match args[0].as_str() {
        "describe" => Request::Describe { id: arg(1)?, for_uid: None },
        "search" => Request::Search { text: arg(1)? },
        "installed" => Request::Installed,
        "component-users" => Request::ComponentUsers { project: arg(1)?, after: args.get(2).cloned().unwrap_or_default() },
        "components" => Request::Components { id: arg(1)?, offset: args.get(2).map(|s| s.parse()).transpose().map_err(|_| "invalid offset")?.unwrap_or(0), revision: args.get(3).cloned().unwrap_or_default() },
        "app-updates" => Request::AppUpdates { after: args.get(1).cloned().unwrap_or_default() },
        "get" => Request::Install { id: arg(1)? },
        "side-load" => Request::InstallLocal { path: std::fs::canonicalize(arg(1)?).map_err(|e| e.to_string())?.display().to_string() },
        "remove" => Request::Uninstall { id: arg(1)? },
        // `opifex sync` (the network), `opifex sync https://…`, or a folder.
        "sync" => Request::Sync { from: match args.get(1) {
            None => String::new(),
            Some(a) if a.starts_with("https://") => a.clone(),
            Some(_) => std::fs::canonicalize(arg(1)?).map_err(|e| e.to_string())?.display().to_string(),
        } },
        "updates" => Request::Updates,
        "klp-list" => Request::KlpList,
        "klp-apply" => Request::KlpApply { id: args.get(1).cloned() },
        "stage-os" => build_stage_os_request(&args[1..])?,
        "os-list" => Request::OsList,
        "os-apply" => build_os_apply_request(&args[1..])?,
        "update-care" => Request::SetUpdates { id: arg(1)?, care: arg(2)? },
        "tick" => Request::Tick,
        "refresh-base" => Request::RefreshBase,
        "catalogs" => Request::Catalogs,
        // `opifex follow <url>` shows what it is; `opifex follow <url> <sha256>
        // [--everyone]` follows it (root; a person adds one on the sheet).
        "follow" => match args.get(2) {
            None => Request::PreviewCatalog { url: arg(1)? },
            Some(sha) => Request::AddCatalog { url: arg(1)?, root_sha256: sha.clone(),
                                               machine: args.iter().any(|a| a == "--everyone"), for_uid: 0 },
        },
        "unfollow" => Request::RemoveCatalog { slug: arg(1)? },
        _ => unreachable!(),
    };
    match opifex::proto::ask(&req)? {
        Response::Error { message } => Err(message),
        Response::AppUpdates { rows } => { println!("{}", serde_json::to_string(&rows).map_err(|e| e.to_string())?); Ok(()) }
        answer @ Response::Components { .. } => { println!("{}", serde_json::to_string(&answer).map_err(|e| e.to_string())?); Ok(()) }
        Response::Installed { apps } => {
            for a in apps { println!("  {:<32} {:<10} {}", a.id, a.version, a.source); }
            Ok(())
        }
        Response::Described { app } => {
            println!("{} ({}) {}", app.name, app.id, app.latest);
            println!("  {}", app.description);
            println!("  catalog {}, publisher {}", app.catalog, app.publisher);
            let source_line = app
                .source_summary
                .as_deref()
                .and_then(opifex::proto::sanitize_source_summary)
                .unwrap_or_else(|| opifex::proto::SOURCE_NOT_PUBLISHED.into());
            println!("  {source_line}");
            println!("  may use: {}", if app.capabilities.is_empty() { "nothing beyond its own window".into() } else { app.capabilities.join(", ") });
            println!("  download {} bytes; installed: {}", app.archive_size, app.installed.as_deref().unwrap_or("no"));
            Ok(())
        }
        Response::Found { ids } => { for i in ids { println!("  {i}"); } Ok(()) }
        Response::Done { id, version } => { println!("opifex: {id} {version}: done"); Ok(()) }
        Response::Synced { entries, releases, others, klp_releases } => {
            if klp_releases > 0 {
                println!("opifex: catalog checked: {entries} entries, {releases} releases, {klp_releases} klp");
            } else {
                println!("opifex: catalog checked: {entries} entries, {releases} releases");
            }
            for o in others {
                println!("  {o}");
            }
            Ok(())
        }
        Response::Catalogs { items } => {
            for c in items {
                let whose = if !c.third_party { "Atrium".to_string() } else if c.machine { "everyone".into() } else { format!("uid {}", c.added_by) };
                println!("{:<24} {:<20} {:>5} releases  for {whose}  {}", if c.slug.is_empty() { "-" } else { &c.slug }, c.name, c.releases, c.url);
                for p in c.publishers {
                    println!("    {p}");
                }
            }
            Ok(())
        }
        Response::CatalogPreview { url, name, root_sha256, warning } => {
            println!("{name} at {url}\nroot.toml sha256 {root_sha256}\n{warning}");
            Ok(())
        }
        Response::CatalogAdded { slug, name, summary } => { println!("opifex: following {name} as {slug}: {summary}"); Ok(()) }
        Response::Updates { items, last_sync, last_error, klp } => {
            println!("last checked: {}{}", if last_sync == 0 { "never".into() } else { format!("{last_sync} (unix time)") },
                     if last_error.is_empty() { String::new() } else { format!(", failed: {last_error}") });
            if items.is_empty() && klp.is_empty() { println!("  everything is up to date"); }
            for u in items {
                let what = match u.action {
                    opifex::updates::Action::Background => "goes in on its own".to_string(),
                    opifex::updates::Action::Notify => "waits for you".to_string(),
                    opifex::updates::Action::Ask => format!("asks for more: {}", u.added.join(", ")),
                    opifex::updates::Action::Refused => format!("refused: {}", u.why),
                };
                println!("  {:<32} {} -> {}  {what}", u.id, u.from, u.to);
            }
            for k in klp {
                let detail = if k.why.is_empty() { k.status.clone() } else { format!("{} ({})", k.status, k.why) };
                println!("  {:<32} klp epoch {} [{}]  {detail}", k.id, k.patch_epoch, k.target_name);
            }
            Ok(())
        }
        Response::KlpListed { items, min_epoch } => {
            println!("klp min_epoch: {min_epoch}");
            if items.is_empty() {
                println!("  no klp entries for this architecture");
            }
            for k in items {
                let detail = if k.why.is_empty() { k.status.clone() } else { format!("{} ({})", k.status, k.why) };
                println!("  {:<32} epoch {:<4} {:<16} {:<8} {detail}", k.id, k.patch_epoch, k.target_name, k.arch);
            }
            Ok(())
        }
        Response::KlpApplied { applied, min_epoch } => {
            if applied.is_empty() {
                println!("opifex: no pending klp patches (min_epoch={min_epoch})");
            } else {
                for k in applied {
                    println!("opifex: applied klp {} (target={}, epoch={})", k.id, k.target_name, k.patch_epoch);
                }
                println!("opifex: klp min_epoch={min_epoch}");
            }
            Ok(())
        }
        Response::OsStaged { release, summary } => {
            println!("opifex: staged OS {release}: {summary}");
            Ok(())
        }
        Response::OsUpdates { updates, running_release } => {
            println!("running release: {}", if running_release.is_empty() { "unknown" } else { &running_release });
            if updates.is_empty() {
                println!("  no OS updates for this architecture");
            }
            for u in updates {
                let delta = if u.has_cas_delta { "cas-delta" } else { "bundle" };
                println!("  {:<24} {:<18} {:<8} {:<10} {}", u.id, u.release, u.arch, delta, u.status);
            }
            Ok(())
        }
        Response::Refreshed { apps, failed } => {
            for a in &apps { println!("opifex: {a}: base files refreshed"); }
            for f in &failed { eprintln!("opifex: {f}"); }
            println!("opifex: {} refreshed, {} failed", apps.len(), failed.len());
            if failed.is_empty() { Ok(()) } else { Err("some apps keep their old base files".into()) }
        }
        Response::Ticked { installed, waiting } => {
            for i in &installed { println!("opifex: updated {i}"); }
            println!("opifex: {} updated, {waiting} waiting", installed.len());
            Ok(())
        }
        Response::Ok => Ok(()),
        Response::LocalPreview { .. } => Err("opifexd: a preview, which only the sheet asks for".into()),
    }
}

fn cmd_cas_pack(args: &[String]) -> Result<(), String> {
    use opifex_catalog::cas::{pack_file_to_store, ChunkEncoding, MAX_TARGET_SIZE};

    let mut input: Option<String> = None;
    let mut index_out: Option<String> = None;
    let mut store_dir: Option<String> = None;
    let mut encoding = ChunkEncoding::Deflate;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index-out" if i + 1 < args.len() => { index_out = Some(args[i + 1].clone()); i += 1; }
            "--store-dir" if i + 1 < args.len() => { store_dir = Some(args[i + 1].clone()); i += 1; }
            "--encoding" if i + 1 < args.len() => { encoding = ChunkEncoding::parse(&args[i + 1])?; i += 1; }
            s if !s.starts_with('-') && input.is_none() => { input = Some(s.to_string()); }
            other => return Err(format!("cas-pack: unknown argument {other}")),
        }
        i += 1;
    }
    let input = input.ok_or("cas-pack <input> --index-out <path> --store-dir <dir>")?;
    let index_out = index_out.ok_or("cas-pack requires --index-out <path>")?;
    let store_dir = store_dir.ok_or("cas-pack requires --store-dir <dir>")?;
    let summary = pack_file_to_store(
        Path::new(&input),
        Path::new(&index_out),
        Path::new(&store_dir),
        encoding,
        MAX_TARGET_SIZE,
    )?;
    println!("{}", serde_json::to_string(&summary).map_err(|e| e.to_string())?);
    Ok(())
}

fn build_stage_os_request(args: &[String]) -> Result<opifex::proto::Request, String> {
    let mut bundle_dir: Option<String> = None;
    let mut manifest: Option<String> = None;
    let mut sig: Option<String> = None;
    let mut rootfs_image: Option<String> = None;
    let mut rootfs_chunks_dir: Option<String> = None;
    let mut rootfs_cas_index: Option<String> = None;
    let mut rootfs_cas_store: Option<String> = None;
    let mut rootfs_cas_url: Option<String> = None;
    let mut rootfs_seed: Option<String> = None;
    let mut slot_a_root: Option<String> = None;
    let mut slot_b_root: Option<String> = None;
    let mut reason: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let next_val = |idx: usize, flag: &str| -> Result<String, String> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("stage-os: {flag} requires an argument"))
        };
        match args[i].as_str() {
            "--bundle-dir" => { bundle_dir = Some(next_val(i, "--bundle-dir")?); i += 1; }
            "--manifest" => { manifest = Some(next_val(i, "--manifest")?); i += 1; }
            "--sig" => { sig = Some(next_val(i, "--sig")?); i += 1; }
            "--rootfs-image" => { rootfs_image = Some(next_val(i, "--rootfs-image")?); i += 1; }
            "--rootfs-chunks-dir" => { rootfs_chunks_dir = Some(next_val(i, "--rootfs-chunks-dir")?); i += 1; }
            "--rootfs-cas-index" => { rootfs_cas_index = Some(next_val(i, "--rootfs-cas-index")?); i += 1; }
            "--rootfs-cas-store" => { rootfs_cas_store = Some(next_val(i, "--rootfs-cas-store")?); i += 1; }
            "--rootfs-cas-url" => { rootfs_cas_url = Some(next_val(i, "--rootfs-cas-url")?); i += 1; }
            "--rootfs-seed" => { rootfs_seed = Some(next_val(i, "--rootfs-seed")?); i += 1; }
            "--slot-a-root" => { slot_a_root = Some(next_val(i, "--slot-a-root")?); i += 1; }
            "--slot-b-root" => { slot_b_root = Some(next_val(i, "--slot-b-root")?); i += 1; }
            "--reason" => { reason = Some(next_val(i, "--reason")?); i += 1; }
            other => return Err(format!("stage-os: unknown flag {other}")),
        }
        i += 1;
    }

    Ok(opifex::proto::Request::StageOs {
        bundle_dir: bundle_dir.ok_or("stage-os requires --bundle-dir <dir>")?,
        manifest: manifest.ok_or("stage-os requires --manifest <path>")?,
        sig: sig.ok_or("stage-os requires --sig <path>")?,
        rootfs_image,
        rootfs_chunks_dir,
        rootfs_cas_index,
        rootfs_cas_store,
        rootfs_cas_url,
        rootfs_seed,
        slot_a_root,
        slot_b_root,
        reason,
    })
}

fn build_os_apply_request(args: &[String]) -> Result<opifex::proto::Request, String> {
    let mut release = None;
    let mut slot_a_root = None;
    let mut slot_b_root = None;
    let mut i = 0;
    while i < args.len() {
        let next_val = |idx: usize, flag: &str| -> Result<String, String> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("os-apply: {flag} requires an argument"))
        };
        match args[i].as_str() {
            "--release" => { release = Some(next_val(i, "--release")?); i += 1; }
            "--slot-a-root" => { slot_a_root = Some(next_val(i, "--slot-a-root")?); i += 1; }
            "--slot-b-root" => { slot_b_root = Some(next_val(i, "--slot-b-root")?); i += 1; }
            other if !other.starts_with('-') && release.is_none() => release = Some(other.to_string()),
            other => return Err(format!("os-apply: unknown flag {other}")),
        }
        i += 1;
    }
    Ok(opifex::proto::Request::OsApply {
        release,
        slot_a_root,
        slot_b_root,
    })
}

fn cmd_rollback(args: &[String]) -> Result<(), String> {
    let (root, _sysroot, rest) = take_root(args);
    let id = rest.first().ok_or("rollback: missing <app-id>")?;
    if !portcullis_toml::validate::is_valid_app_id(id) { return Err("invalid app id".into()); }
    let switch = legacy_lock(&root)?;
    if root.join("apps").join(id).join(opifex::revision::MARKER).try_exists().map_err(|e| e.to_string())? || std::env::var_os("OPIFEX_SOCKET").is_some() {
        drop(switch);
        let req = match rest.as_slice() {
            [_] => opifex::proto::Request::Rollback { id: id.clone() },
            [_, flag, current, target] if flag == "--confirm" => opifex::proto::Request::ConfirmRollback {
                id: id.clone(), current: current.clone(), target: target.clone(),
            },
            _ => return Err("rollback <id> [--confirm <current> <target>]".into()),
        };
        return match opifex::proto::ask(&req)? {
            opifex::proto::Response::Done { id, version } => { println!("{id} rolled back to {version}"); Ok(()) }
            opifex::proto::Response::Error { message } => Err(message),
            _ => Err("unexpected rollback response".into()),
        };
    }
    let dest = app::rollback(&root, id)?;
    println!("opifex: {id} rolled back -> {}", dest.display());
    Ok(())
}

/// `opifex driver-for usb <vvvv:pppp> [<cc/ss/pp>] | hid <page>`: what the
/// synced catalog has for a device (devices.idx; nothing leaves the machine).
fn driver_for(args: &[String]) -> Result<(), String> {
    let state = std::env::var("OPIFEX_STATE").unwrap_or_else(|_| "/var/db/atrium/opifex".into());
    let idx = std::fs::read_to_string(Path::new(&state).join(opifex::driver::IDX)).map_err(|e| format!("{state}/devices.idx: {e} (sync first)"))?;
    let hex = |s: &str| u16::from_str_radix(s, 16).map_err(|_| format!("{s}: not hex"));
    let hits = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["usb", ids, ref rest @ ..] => {
            let id = opifex_catalog::driver::usb_id(ids).ok_or("usb: vvvv:pppp")?;
            let mut c = [0u8; 3];
            if let Some(cl) = rest.first() {
                for (i, p) in cl.split('/').take(3).enumerate() { c[i] = hex(p)? as u8; }
            }
            opifex::driver::lookup(&idx, Some((id, c)), &[])
        }
        ["hid", page] => opifex::driver::lookup(&idx, None, &[hex(page)?]),
        _ => return Err("driver-for usb <vvvv:pppp> [<cc/ss/pp>] | hid <page>".into()),
    };
    if hits.is_empty() { println!("opifex: no driver in the catalog for it"); }
    for h in hits { println!("  {h}"); }
    Ok(())
}

/// `opifex font|driver|firmware|runtime pack <tree> --manifest <toml> [--sign <key.pem>]`.
fn cmd_pack_kind(kind: &str, args: &[String]) -> Result<(), String> {
    let (mut manifest, mut sign, mut pos) = (None::<String>, None::<String>, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--manifest" => manifest = it.next().cloned(),
            "--sign" => sign = it.next().cloned(),
            o if o.starts_with("--") => return Err(format!("font: unknown flag {o}")),
            o => pos.push(o.to_string()),
        }
    }
    let ["pack", tree] = pos.iter().map(String::as_str).collect::<Vec<_>>()[..] else {
        return Err(format!("{kind} pack <tree> --manifest <atrium.toml> [--sign <key.pem>]"));
    };
    let t = std::fs::read_to_string(manifest.ok_or(format!("{kind} pack: --manifest <toml>"))?).map_err(|e| e.to_string())?;
    let key = match sign {
        Some(k) => {
            portcullis_token::install();
            Some(std::fs::read_to_string(&k).map_err(|e| format!("{k}: {e}"))?)
        }
        None => None,
    };
    let tree = Path::new(tree);
    let (id, version, content) = match kind {
        "runtime" => { let m = opifex::shared_runtime::pack(tree, &t, key.as_deref())?; (m.id, m.version, m.content) }
        "font" => { let m = opifex::font::pack(tree, &t, key.as_deref())?; (m.font.id, m.font.version, m.font.content) }
        "driver" => { let m = opifex::driver::pack_driver(tree, &t, key.as_deref())?; (m.driver.id, m.driver.version, m.driver.content) }
        _ => { let m = opifex::driver::pack_firmware(tree, &t, key.as_deref())?; (m.firmware.id, m.firmware.version, m.firmware.content) }
    };
    println!("opifex: packed {kind} {id} {version} (content {content}){}", if key.is_some() { ", signed" } else { ", NOT signed" });
    Ok(())
}

/// `opifex update-all` (root): apply every waiting update that isn't
/// refused, the administrator's batched approval (§11).
fn update_all() -> Result<(), String> {
    use opifex::proto::{Request, Response};
    use opifex::updates::Action;
    let Response::Updates { items, .. } = opifex::proto::ask(&Request::Updates)? else { return Err("opifexd: unexpected answer".into()) };
    let mut failed = 0;
    for u in items.iter().filter(|u| u.action != Action::Refused) {
        match opifex::proto::ask(&Request::Install { id: u.id.clone() })? {
            Response::Done { id, version } => println!("opifex: {id} {version}: done"),
            Response::Error { message } => { eprintln!("opifex: {}: {message}", u.id); failed += 1; }
            other => { eprintln!("opifex: {}: {other:?}", u.id); failed += 1; }
        }
    }
    if failed > 0 { Err(format!("{failed} update(s) failed")) } else { Ok(()) }
}

fn cmd_layer(args: &[String]) -> Result<(), String> {
    let (root, _sysroot, rest) = take_root(args);
    let mut pos: Vec<&str> = Vec::new();
    let (mut manifest, mut sign, mut keys_dir, mut arch, mut unsigned) =
        (None::<String>, None::<String>, layer::PLATFORM_KEYS.to_string(), portcullis_toml::layer::host_arch().to_string(), false);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--manifest" => manifest = Some(val()?),
            "--sign" => sign = Some(val()?),
            "--keys" => keys_dir = val()?,
            "--arch" => arch = val()?,
            "--allow-unsigned" => unsigned = true,
            o if o.starts_with("--") => return Err(format!("layer: unknown flag {o}")),
            o => pos.push(o),
        }
    }
    match pos.as_slice() {
        ["pack", tree] => {
            let t = std::fs::read_to_string(manifest.ok_or("layer pack: --manifest <toml>")?).map_err(|e| e.to_string())?;
            let key = match sign {
                Some(k) => {
                    portcullis_token::install();
                    Some(std::fs::read_to_string(&k).map_err(|e| format!("{k}: {e}"))?)
                }
                None => None,
            };
            let m = layer::pack(Path::new(tree), &t, key.as_deref())?;
            println!("opifex: packed {} ({}, content {}){}", m.reference(), m.layer.arch, m.layer.content,
                     if key.is_some() { ", signed" } else { ", NOT signed" });
            Ok(())
        }
        ["install", dir] => {
            let keys = load_publishers(&keys_dir);
            let (m, dest) = layer::install(Path::new(dir), &layer::InstallOpts { root: &root, keys: &keys, arch: &arch, allow_unsigned: unsigned })?;
            println!("opifex: layer {} installed -> {}", m.reference(), dest.display());
            Ok(())
        }
        ["list"] => {
            let v = layer::list(&root);
            if v.is_empty() {
                println!("opifex: no layers under {}", root.join("layers").display());
            }
            for (r, m) in v {
                println!("  {r:<24} {:<8} {}", m.layer.arch, m.layer.summary);
            }
            Ok(())
        }
        ["remove", r] => {
            let d = layer::remove(&root, r)?;
            println!("opifex: removed {}", d.display());
            Ok(())
        }
        _ => Err("layer: pack <tree> | install <dir> | list | remove <name@version>".into()),
    }
}

fn cmd_list(args: &[String]) -> Result<(), String> {
    let (root, _sysroot, _rest) = take_root(args);
    let apps = root.join("apps");
    let Ok(entries) = std::fs::read_dir(&apps) else {
        println!("opifex: no apps installed under {}", apps.display());
        return Ok(());
    };
    let mut rows: Vec<(String, String, String)> = Vec::new();
    for e in entries.flatten() {
        let m = e.path().join("atrium.toml");
        if let Ok(text) = std::fs::read_to_string(&m) {
            if let Ok(man) = portcullis_toml::Manifest::from_str(&text) {
                rows.push((man.app.id, man.app.name, man.app.entry));
            }
        }
    }
    rows.sort();
    if rows.is_empty() {
        println!("opifex: no apps installed under {}", apps.display());
    }
    for (id, name, entry) in rows {
        println!("  {id:<28} {name:<20} {entry}");
    }
    Ok(())
}

fn cmd_uninstall(args: &[String]) -> Result<(), String> {
    let (root, _sysroot, rest) = take_root(args);
    let id = rest.first().ok_or("uninstall: missing <app-id>")?;
    let switch = legacy_lock(&root)?;
    if !portcullis_toml::validate::is_valid_app_id(id) { return Err("invalid app id".into()); }
    if root.join("apps").join(id).join(opifex::revision::MARKER).try_exists().map_err(|e| e.to_string())? {
        drop(switch);
        ask_daemon(&["remove".into(), id.clone()])?;
        let overlay = root.join("overlays").join(id);
        if overlay.try_exists().map_err(|e| e.to_string())? { std::fs::remove_dir_all(overlay).map_err(|e| e.to_string())?; }
        return Ok(());
    }
    let mut removed = false;
    for p in [root.join("apps").join(id), root.join("overlays").join(id), app::state(&root).join("prev").join(id)] {
        if p.exists() {
            std::fs::remove_dir_all(&p).map_err(|e| format!("remove {}: {e}", p.display()))?;
            println!("opifex: removed {}", p.display());
            removed = true;
        }
    }
    if !removed {
        return Err(format!("{id} is not installed under {}", root.display()));
    }
    Ok(())
}

// ── trust ─────────────────────────────────────────────────────────────────────

fn load_publishers(dir: &str) -> Vec<String> {
    let mut keys = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("pem") {
                if let Ok(pem) = std::fs::read_to_string(&p) { keys.push(pem); }
            }
        }
    }
    keys
}

// ── source rebuild (opifex.md §10.5, fabrica.md §5–§6) ────────────────────────

const MAX_CATALOG_TOML_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RELEASE_TOML_BYTES: usize = 512 * 1024;
const MAX_DEV_KEY_BYTES: u64 = 16 * 1024;
const MAX_JAILD_SOCKET_PATH_BYTES: usize = 104;
const SYSTEM_FABRICA_BIN: &str = "/usr/local/bin/fabrica";

struct TempReleaseFile {
    dir: PathBuf,
    file: PathBuf,
}

impl Drop for TempReleaseFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn cmd_source(args: &[String]) -> Result<(), String> {
    let mut id: Option<String> = None;
    let mut source_dir: Option<String> = None;
    let mut out_dir: Option<String> = None;
    let mut state_dir: Option<String> = None;
    let mut arch: Option<String> = None;
    let mut version: Option<String> = None;
    let mut vendor_dir: Option<String> = None;
    let mut vendor_archive: Option<String> = None;
    let mut dev_tag: Option<String> = None;
    let mut enforce_license = false;
    let mut fabrica: Option<String> = None;
    let mut fetch_cmd: Option<String> = None;
    let mut fetch_dir: Option<String> = None;
    let mut keep_work = false;
    let mut use_jail = false;
    let mut jaild_socket: Option<String> = None;
    let mut do_install = false;
    let mut install_root: Option<String> = None;
    let mut install_sysroot: Option<String> = None;
    let mut dev_key: Option<String> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--source-dir" => take_unique_flag(&mut source_dir, it.next(), "--source-dir")?,
            "--out" => take_unique_flag(&mut out_dir, it.next(), "--out")?,
            "--state" => take_unique_flag(&mut state_dir, it.next(), "--state")?,
            "--arch" => take_unique_flag(&mut arch, it.next(), "--arch")?,
            "--version" => take_unique_flag(&mut version, it.next(), "--version")?,
            "--vendor-dir" => take_unique_flag(&mut vendor_dir, it.next(), "--vendor-dir")?,
            "--vendor-archive" => {
                take_unique_flag(&mut vendor_archive, it.next(), "--vendor-archive")?
            }
            "--dev-tag" => take_unique_flag(&mut dev_tag, it.next(), "--dev-tag")?,
            "--enforce-license" => enforce_license = true,
            "--fabrica" => take_unique_flag(&mut fabrica, it.next(), "--fabrica")?,
            "--fetch-cmd" => take_unique_flag(&mut fetch_cmd, it.next(), "--fetch-cmd")?,
            "--fetch-dir" => take_unique_flag(&mut fetch_dir, it.next(), "--fetch-dir")?,
            "--keep-work" => keep_work = true,
            "--jail" => use_jail = true,
            "--jaild-socket" => take_unique_flag(&mut jaild_socket, it.next(), "--jaild-socket")?,
            "--install" => do_install = true,
            "--root" => take_unique_flag(&mut install_root, it.next(), "--root")?,
            "--sysroot" => take_unique_flag(&mut install_sysroot, it.next(), "--sysroot")?,
            "--dev-key" => take_unique_flag(&mut dev_key, it.next(), "--dev-key")?,
            other if other.starts_with('-') => {
                return Err(format!("source: unknown flag {other:?}"));
            }
            positional => {
                if id.is_some() {
                    return Err(format!("source: unexpected extra argument {positional:?}"));
                }
                id = Some(positional.to_string());
            }
        }
    }

    let id = id.ok_or_else(|| {
        "source: usage: opifex source <id> (--source-dir <dir> | --fetch-cmd <bin> | --fetch-dir <dir>) --out <dir> [--state <dir>] [--arch <a>] [--version <ver>] [--vendor-dir <dir> | --vendor-archive <tar>] [--dev-tag <tag>] [--enforce-license] [--keep-work] [--jail [--jaild-socket <path>]] [--fabrica <path>] [--install [--root <dir>] [--sysroot <dir>] [--dev-key <pem>]]".to_string()
    })?;
    validate_source_pkg_id(&id)?;

    if source_dir.is_none() && fetch_cmd.is_none() && fetch_dir.is_none() {
        return Err(
            "source: specify --source-dir <dir>, --fetch-cmd <bin>, or --fetch-dir <dir>".into(),
        );
    }
    if vendor_dir.is_some() && vendor_archive.is_some() {
        return Err("source: specify at most one of --vendor-dir or --vendor-archive".into());
    }
    let out_dir = out_dir.ok_or("source: --out <dir> is required")?;
    validate_path_arg("--out", &out_dir)?;
    if let Some(s) = &source_dir {
        validate_path_arg("--source-dir", s)?;
    }
    if let Some(v) = &vendor_dir {
        validate_path_arg("--vendor-dir", v)?;
    }
    if let Some(v) = &vendor_archive {
        validate_path_arg("--vendor-archive", v)?;
    }
    if let Some(s) = &state_dir {
        validate_path_arg("--state", s)?;
    }

    let arch = arch.unwrap_or_else(|| portcullis_toml::layer::host_arch().to_string());
    if !matches!(arch.as_str(), "aarch64" | "amd64") {
        return Err(format!("source: --arch {arch:?} must be aarch64 or amd64"));
    }

    if let Some(ver) = &version {
        if ver.is_empty()
            || ver.len() > 64
            || ver.starts_with('-')
            || !ver.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(format!("source: invalid --version {ver:?}"));
        }
    }

    if let Some(tag) = &dev_tag {
        validate_source_dev_tag(tag)?;
    }

    if jaild_socket.is_some() && !use_jail {
        return Err("source: --jaild-socket requires --jail".into());
    }
    let validated_jaild_socket = match &jaild_socket {
        Some(sock) => Some(validate_jaild_socket_path(Path::new(sock))?),
        None => None,
    };

    if !do_install {
        if install_root.is_some() {
            return Err("source: --root requires --install".into());
        }
        if install_sysroot.is_some() {
            return Err("source: --sysroot requires --install".into());
        }
        if dev_key.is_some() {
            return Err("source: --dev-key requires --install".into());
        }
    }

    let resolved_root = match &install_root {
        Some(r) => validate_install_root(Path::new(r))?,
        None => PathBuf::from(DEFAULT_ROOT),
    };
    let resolved_sysroot = match &install_sysroot {
        Some(s) => validate_existing_safe_dir("--sysroot", Path::new(s))?,
        None => PathBuf::from(DEFAULT_SYSROOT),
    };
    let validated_dev_key = match &dev_key {
        Some(k) => Some(validate_dev_key_path(Path::new(k))?),
        None => None,
    };

    let validated_fetch_dir = match &fetch_dir {
        Some(d) => Some(validate_existing_safe_dir("--fetch-dir", Path::new(d))?),
        None => None,
    };
    let validated_fetch_cmd = match &fetch_cmd {
        Some(bin) => Some(validate_exec_bin("fetch-cmd", Path::new(bin))?),
        None => None,
    };

    let state = match state_dir {
        Some(s) => PathBuf::from(s),
        None => match std::env::var_os("OPIFEX_STATE") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => PathBuf::from(portcullis_trust::OPIFEX_STATE),
        },
    };

    let cat_dir = resolve_catalog_dir(&state)?;
    let local = opifex_catalog::Client::open(&cat_dir).local()?;
    let release = select_source_release(&local, &id, &arch, version.as_deref())?;

    let Some(prov) = &release.source else {
        return Err(format!(
            "source: {} {} ({}): source not published",
            release.id, release.version, release.arch
        ));
    };
    prov.validate()
        .map_err(|e| format!("source: invalid catalog provenance: {e}"))?;

    let install_trust = if do_install {
        if release.kind != "app" {
            return Err(format!(
                "source: --install only supports app bundles (got kind {:?})",
                release.kind
            ));
        }
        Some(resolve_release_trust_keys(&cat_dir, &local, release)?)
    } else {
        None
    };

    let fabrica_bin = resolve_fabrica_bin(fabrica.as_deref().map(Path::new))?;
    let tmp = write_temp_release(release)?;

    let mut cmd = std::process::Command::new(&fabrica_bin);
    cmd.arg("rebuild-release").arg(&tmp.file);
    if let Some(src) = &source_dir {
        cmd.arg("--source-dir").arg(src);
    }
    if let Some(vendor) = &vendor_dir {
        cmd.arg("--vendor-dir").arg(vendor);
    }
    if let Some(vendor_arc) = &vendor_archive {
        cmd.arg("--vendor-archive").arg(vendor_arc);
    }
    if let Some(fc) = &validated_fetch_cmd {
        cmd.arg("--fetch-cmd").arg(fc);
    }
    if let Some(fd) = &validated_fetch_dir {
        cmd.arg("--fetch-dir").arg(fd);
    }
    cmd.arg("--out").arg(&out_dir);
    if let Some(tag) = &dev_tag {
        cmd.arg("--dev-tag").arg(tag);
    }
    if enforce_license {
        cmd.arg("--enforce-license");
    }
    if keep_work {
        cmd.arg("--keep-work");
    }
    if use_jail {
        cmd.arg("--jail");
    }
    if let Some(sock) = &validated_jaild_socket {
        cmd.arg("--jaild-socket").arg(sock);
    }

    let status = cmd
        .status()
        .map_err(|e| format!("source: execute {}: {e}", fabrica_bin.display()))?;
    drop(tmp);

    if !status.success() {
        return if let Some(code) = status.code() {
            Err(format!("source: fabrica exited with status {code}"))
        } else {
            Err("source: fabrica terminated by signal".into())
        };
    }

    if do_install {
        let (pem, forbidden_dev_keys) = install_trust
            .as_ref()
            .ok_or_else(|| "source: internal error: missing resolved signer key".to_string())?;
        let expected_dev_tag = dev_tag.as_deref().unwrap_or("local");
        source_install_handoff(
            Path::new(&out_dir),
            release,
            pem,
            forbidden_dev_keys,
            expected_dev_tag,
            &resolved_root,
            &resolved_sysroot,
            validated_dev_key.as_deref(),
        )?;
    }

    Ok(())
}

fn take_unique_flag(
    slot: &mut Option<String>,
    val: Option<&String>,
    flag: &str,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("source: duplicate flag {flag}"));
    }
    let v = val.ok_or_else(|| format!("source: {flag} requires a value"))?;
    if v.is_empty() || v.contains('\0') {
        return Err(format!("source: {flag} value must be non-empty without NUL"));
    }
    *slot = Some(v.clone());
    Ok(())
}

fn validate_path_arg(flag: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('-')
        || value.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("source: invalid {flag} path {value:?}"));
    }
    Ok(())
}

fn validate_source_pkg_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 128
        || id.starts_with('-')
        || id.starts_with('.')
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(format!("source: invalid package id {id:?}"));
    }
    if id.starts_with("dev.") {
        return Err(format!("source: dev. id {id:?} is never in a catalog"));
    }
    Ok(())
}

fn validate_source_dev_tag(tag: &str) -> Result<(), String> {
    let b = tag.as_bytes();
    let Some(&first) = b.first() else {
        return Err("source: --dev-tag must not be empty".into());
    };
    if b.len() > 32
        || !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || tag.ends_with('-')
        || tag.contains("--")
        || !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    {
        return Err(format!("source: invalid --dev-tag {tag:?}"));
    }
    Ok(())
}

fn resolve_catalog_dir(state: &Path) -> Result<PathBuf, String> {
    let direct = state.join(opifex_catalog::LOCAL);
    match std::fs::symlink_metadata(&direct) {
        Ok(m) => {
            if !m.file_type().is_file() {
                return Err(format!("source: {} is not a regular file", direct.display()));
            }
            if m.len() > MAX_CATALOG_TOML_BYTES {
                return Err(format!(
                    "source: {} exceeds {MAX_CATALOG_TOML_BYTES} byte limit",
                    direct.display()
                ));
            }
            return Ok(state.to_path_buf());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("source: {}: {e}", direct.display())),
    }

    let sub_dir = state.join("catalog");
    match std::fs::symlink_metadata(&sub_dir) {
        Ok(m) => {
            if !m.file_type().is_dir() {
                return Err(format!("source: {} is not a real directory", sub_dir.display()));
            }
            let nested = sub_dir.join(opifex_catalog::LOCAL);
            match std::fs::symlink_metadata(&nested) {
                Ok(nm) => {
                    if !nm.file_type().is_file() {
                        return Err(format!("source: {} is not a regular file", nested.display()));
                    }
                    if nm.len() > MAX_CATALOG_TOML_BYTES {
                        return Err(format!(
                            "source: {} exceeds {MAX_CATALOG_TOML_BYTES} byte limit",
                            nested.display()
                        ));
                    }
                    return Ok(sub_dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("source: {}: {e}", nested.display())),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("source: {}: {e}", sub_dir.display())),
    }

    Err(format!(
        "source: no synced catalog found under {} (sync first)",
        state.display()
    ))
}

fn select_source_release<'a>(
    local: &'a opifex_catalog::Local,
    id: &str,
    arch: &str,
    version: Option<&str>,
) -> Result<&'a opifex_catalog::Release, String> {
    let release = match version {
        None => match local.latest(id, arch) {
            Some(r) => r,
            None => {
                if local
                    .releases
                    .iter()
                    .any(|r| r.id == id && (r.arch == arch || r.arch == opifex_catalog::font::ARCH))
                {
                    return Err(format!(
                        "source: all releases of {id} ({arch}) have been yanked"
                    ));
                }
                return Err(format!(
                    "source: release {id} ({arch}) not found in synced catalog"
                ));
            }
        },
        Some(ver) => {
            if local.is_revoked(id, ver) {
                return Err(format!("source: release {id} {ver} has been revoked"));
            }
            if local.yanked.iter().any(|(i, v)| i == id && v == ver) {
                return Err(format!("source: release {id} {ver} has been yanked"));
            }
            local
                .releases
                .iter()
                .find(|r| r.id == id && r.version == ver && r.arch == arch)
                .or_else(|| {
                    local.releases.iter().find(|r| {
                        r.id == id && r.version == ver && r.arch == opifex_catalog::font::ARCH
                    })
                })
                .ok_or_else(|| {
                    format!("source: release {id} {ver} ({arch}) not found in synced catalog")
                })?
        }
    };
    if local.is_revoked(&release.id, &release.version) {
        return Err(format!(
            "source: release {} {} has been revoked",
            release.id, release.version
        ));
    }
    Ok(release)
}

fn resolve_release_trust_keys(
    cat_dir: &Path,
    local: &opifex_catalog::Local,
    release: &opifex_catalog::Release,
) -> Result<(String, std::collections::HashSet<String>), String> {
    let mut forbidden = std::collections::HashSet::new();
    forbidden.insert(release.signer.clone());
    for p in &local.publishers {
        forbidden.insert(p.key_id.clone());
        if let Ok(id) = opifex_catalog::key_id(&p.key) {
            forbidden.insert(id);
        }
        for past_id in &p.past {
            forbidden.insert(past_id.clone());
        }
        for past_pem in &p.past_keys {
            if let Ok(id) = opifex_catalog::key_id(past_pem) {
                forbidden.insert(id);
            }
        }
    }

    let root_bytes = opifex::content::read_regular_nofollow(
        &cat_dir.join(opifex_catalog::ROOT),
        MAX_CATALOG_TOML_BYTES,
    )
    .map_err(|e| format!("source: pinned {}: {e}", opifex_catalog::ROOT))?;
    let root_text = std::str::from_utf8(&root_bytes)
        .map_err(|_| format!("source: pinned {} is not UTF-8", opifex_catalog::ROOT))?;
    let root = opifex_catalog::Root::parse(root_text)
        .map_err(|e| format!("source: pinned {}: {e}", opifex_catalog::ROOT))?;
    for k in &root.keys {
        let kid = opifex_catalog::key_id(&k.pem)
            .map_err(|e| format!("source: pinned {} key id: {e}", opifex_catalog::ROOT))?;
        forbidden.insert(kid);
    }

    let signer_pem = if !release.publisher.is_empty() {
        let publisher = local
            .publishers
            .iter()
            .find(|p| p.id == release.publisher)
            .ok_or_else(|| {
                format!(
                    "source: publisher {:?} for {} not found in synced catalog",
                    release.publisher, release.id
                )
            })?;
        if publisher.key_id == release.signer {
            publisher.key.clone()
        } else if let Some(idx) = publisher.past.iter().position(|k| k == &release.signer) {
            publisher.past_keys.get(idx).cloned().ok_or_else(|| {
                format!(
                    "source: rotated publisher key {} missing PEM in synced catalog",
                    release.signer
                )
            })?
        } else {
            return Err(format!(
                "source: release signer {} does not match publisher {}",
                release.signer, release.publisher
            ));
        }
    } else {
        root.key(&release.signer)
            .map(|k| k.pem.clone())
            .ok_or_else(|| {
                format!(
                    "source: signer {} for {} not found in pinned {}",
                    release.signer,
                    release.id,
                    opifex_catalog::ROOT
                )
            })?
    };

    Ok((signer_pem, forbidden))
}

fn resolve_fabrica_bin(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return validate_exec_bin("fabrica", p);
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("fabrica"));
        }
    }
    candidates.push(PathBuf::from(SYSTEM_FABRICA_BIN));

    for cand in candidates {
        match std::fs::symlink_metadata(&cand) {
            Ok(_) => return validate_exec_bin("fabrica", &cand),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("source: fabrica {}: {e}", cand.display())),
        }
    }

    Err(format!(
        "source: fabrica binary not found (checked sibling of opifex and {SYSTEM_FABRICA_BIN}; pass --fabrica <path>)"
    ))
}

fn validate_exec_bin(label: &str, p: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;

    let raw = p
        .to_str()
        .ok_or_else(|| format!("source: {label}: path is not valid UTF-8"))?;
    validate_path_arg(label, raw)?;
    if !p.is_absolute() && !raw.contains('/') {
        return Err(format!(
            "source: {label} {raw:?}: must be an explicit path (no $PATH lookup)"
        ));
    }

    let meta = std::fs::symlink_metadata(p)
        .map_err(|e| format!("source: {label} {}: {e}", p.display()))?;
    check_exec_metadata(label, p, &meta)?;

    let canon = std::fs::canonicalize(p)
        .map_err(|e| format!("source: {label} {}: {e}", p.display()))?;
    if !canon.is_absolute() {
        return Err(format!(
            "source: {label} {} did not resolve to an absolute path",
            p.display()
        ));
    }
    let canon_meta = std::fs::symlink_metadata(&canon)
        .map_err(|e| format!("source: {label} {}: {e}", canon.display()))?;
    check_exec_metadata(label, &canon, &canon_meta)?;
    if (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino()) {
        return Err(format!(
            "source: {label} {} changed during verification",
            p.display()
        ));
    }
    // Forbid executables sitting directly in sticky world-writable dirs (e.g. `/tmp/bin`)
    // for all users, and enforce root-owned/non-writable ancestors when invoked as root.
    check_safe_ancestors(label, &canon, true)?;
    Ok(canon)
}

fn check_exec_metadata(label: &str, p: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    if meta.file_type().is_symlink() {
        return Err(format!(
            "source: {label} {}: symlinks are not allowed",
            p.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "source: {label} {}: not a regular file",
            p.display()
        ));
    }
    let mode = meta.mode();
    if mode & 0o002 != 0 {
        return Err(format!(
            "source: {label} {}: refusing world-writable binary (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    if mode & 0o6000 != 0 {
        return Err(format!(
            "source: {label} {}: refusing setuid/setgid binary (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    if mode & 0o111 == 0 {
        return Err(format!(
            "source: {label} {}: binary is not executable (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        if meta.uid() != 0 {
            return Err(format!(
                "source: {label} {}: must be root-owned when invoked as root",
                p.display()
            ));
        }
        if mode & 0o020 != 0 {
            return Err(format!(
                "source: {label} {}: refusing group-writable binary when invoked as root",
                p.display()
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_ancestor_mode(
    label: &str,
    canon: &Path,
    anc: &Path,
    depth: usize,
    uid: u32,
    pmode: u32,
    euid: u32,
    forbid_sticky_immediate_parent: bool,
) -> Result<(), String> {
    let immediate_world_writable = depth == 0 && (forbid_sticky_immediate_parent || euid == 0);
    if pmode & 0o002 != 0 && (pmode & 0o1000 == 0 || immediate_world_writable) {
        return Err(format!(
            "source: {label} {}: refusing path in world-writable directory {} (mode {:04o})",
            canon.display(),
            anc.display(),
            pmode & 0o7777
        ));
    }
    // When invoked as root, every ancestor must be root-owned so a non-root user
    // cannot rename an upper directory out from under the validated target.
    // Group-writable ancestors are also refused unless sticky at `depth > 0`
    // (e.g. root-owned `1777` `/tmp` or `/var/tmp` above a root-owned `0700` dir,
    // where POSIX sticky semantics forbid non-root rename/unlink of the root child).
    if euid == 0 {
        if uid != 0 {
            return Err(format!(
                "source: {label} {}: ancestor {} must be root-owned when invoked as root (uid {uid})",
                canon.display(),
                anc.display()
            ));
        }
        if pmode & 0o020 != 0 && (pmode & 0o1000 == 0 || depth == 0) {
            return Err(format!(
                "source: {label} {}: ancestor {} must not be group-writable when invoked as root (mode {:04o})",
                canon.display(),
                anc.display(),
                pmode & 0o7777
            ));
        }
    }
    Ok(())
}

fn check_safe_ancestors(
    label: &str,
    canon: &Path,
    forbid_sticky_immediate_parent: bool,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    for (depth, anc) in canon.ancestors().skip(1).enumerate() {
        let pm = std::fs::symlink_metadata(anc)
            .map_err(|e| format!("source: {label} ancestor {}: {e}", anc.display()))?;
        check_ancestor_mode(
            label,
            canon,
            anc,
            depth,
            pm.uid(),
            pm.mode(),
            euid,
            forbid_sticky_immediate_parent,
        )?;
    }
    Ok(())
}

fn validate_existing_safe_dir(label: &str, p: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    let raw = p
        .to_str()
        .ok_or_else(|| format!("source: {label}: path is not valid UTF-8"))?;
    validate_path_arg(label, raw)?;
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("source: {label} {raw:?}: '..' is not allowed"));
    }

    let meta = std::fs::symlink_metadata(p)
        .map_err(|e| format!("source: {label} {}: {e}", p.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "source: {label} {}: symlinks are not allowed",
            p.display()
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "source: {label} {}: not a directory",
            p.display()
        ));
    }
    let mode = meta.mode();
    if mode & 0o002 != 0 {
        return Err(format!(
            "source: {label} {}: refusing world-writable directory (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 && (meta.uid() != 0 || mode & 0o020 != 0) {
        return Err(format!(
            "source: {label} {}: must be root-owned and not group-writable when invoked as root",
            p.display()
        ));
    }

    let canon = std::fs::canonicalize(p)
        .map_err(|e| format!("source: {label} {}: {e}", p.display()))?;
    let canon_meta = std::fs::symlink_metadata(&canon)
        .map_err(|e| format!("source: {label} {}: {e}", canon.display()))?;
    if (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino()) {
        return Err(format!(
            "source: {label} {} changed during verification",
            p.display()
        ));
    }
    check_safe_ancestors(label, &canon, false)?;
    Ok(canon)
}

fn validate_jaild_socket_path(p: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::Component;

    let raw = p
        .to_str()
        .ok_or_else(|| "source: --jaild-socket path is not valid UTF-8".to_string())?;
    validate_path_arg("--jaild-socket", raw)?;
    if raw.len() > MAX_JAILD_SOCKET_PATH_BYTES {
        return Err(format!(
            "source: --jaild-socket path exceeds {MAX_JAILD_SOCKET_PATH_BYTES} byte limit"
        ));
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("source: --jaild-socket path must contain printable ASCII without whitespace".into());
    }
    if !p.is_absolute() {
        return Err(format!(
            "source: --jaild-socket {raw:?} must be an absolute path"
        ));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("source: --jaild-socket {raw:?}: '..' is not allowed"));
    }

    let meta = std::fs::symlink_metadata(p)
        .map_err(|e| format!("source: --jaild-socket {}: {e}", p.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "source: --jaild-socket {}: symlinks are not allowed",
            p.display()
        ));
    }
    if !meta.file_type().is_socket() {
        return Err(format!(
            "source: --jaild-socket {}: not a Unix domain socket",
            p.display()
        ));
    }
    let mode = meta.mode();
    if mode & 0o002 != 0 {
        return Err(format!(
            "source: --jaild-socket {}: refusing world-writable socket (mode {:04o})",
            p.display(),
            mode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 && (meta.uid() != 0 || mode & 0o020 != 0) {
        return Err(format!(
            "source: --jaild-socket {}: must be root-owned and not group-writable when invoked as root",
            p.display()
        ));
    }

    let parent = p
        .parent()
        .ok_or_else(|| "source: --jaild-socket missing parent directory".to_string())?;
    let file_name = p
        .file_name()
        .ok_or_else(|| "source: --jaild-socket missing socket name".to_string())?;
    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|e| format!("source: --jaild-socket parent {}: {e}", parent.display()))?;
    let canon = canon_parent.join(file_name);
    let canon_str = canon
        .to_str()
        .ok_or_else(|| "source: --jaild-socket canonical path is not valid UTF-8".to_string())?;
    if canon_str.len() > MAX_JAILD_SOCKET_PATH_BYTES {
        return Err(format!(
            "source: --jaild-socket canonical path exceeds {MAX_JAILD_SOCKET_PATH_BYTES} byte limit"
        ));
    }
    let canon_meta = std::fs::symlink_metadata(&canon)
        .map_err(|e| format!("source: --jaild-socket {}: {e}", canon.display()))?;
    if !canon_meta.file_type().is_socket()
        || (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino())
    {
        return Err(format!(
            "source: --jaild-socket {} changed during verification",
            p.display()
        ));
    }
    check_safe_ancestors("jaild-socket", &canon, true)?;
    Ok(canon)
}

fn validate_install_root(p: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    let raw = p
        .to_str()
        .ok_or_else(|| "source: --root path is not valid UTF-8".to_string())?;
    validate_path_arg("--root", raw)?;
    if !p.is_absolute() {
        return Err(format!("source: --root {raw:?} must be an absolute path"));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("source: --root {raw:?}: '..' is not allowed"));
    }

    // Walk up from `p` to find the deepest existing path component (never following a symlink at it).
    let mut deepest_existing: Option<&Path> = None;
    for anc in p.ancestors() {
        match std::fs::symlink_metadata(anc) {
            Ok(_) => {
                deepest_existing = Some(anc);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("source: --root {}: {e}", anc.display())),
        }
    }
    let deepest = deepest_existing
        .ok_or_else(|| format!("source: --root {}: no existing ancestor", p.display()))?;
    let deepest_meta = std::fs::symlink_metadata(deepest)
        .map_err(|e| format!("source: --root {}: {e}", deepest.display()))?;
    if deepest_meta.file_type().is_symlink() {
        return Err(format!(
            "source: --root {}: symlinks are not allowed ({})",
            p.display(),
            deepest.display()
        ));
    }
    if !deepest_meta.file_type().is_dir() {
        return Err(format!(
            "source: --root {}: {} is not a directory",
            p.display(),
            deepest.display()
        ));
    }
    let dmode = deepest_meta.mode();
    if dmode & 0o002 != 0 {
        return Err(format!(
            "source: --root {}: refusing world-writable directory {} (mode {:04o})",
            p.display(),
            deepest.display(),
            dmode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 && (deepest_meta.uid() != 0 || dmode & 0o020 != 0) {
        return Err(format!(
            "source: --root {}: {} must be root-owned and not group-writable when invoked as root",
            p.display(),
            deepest.display()
        ));
    }
    let canon_deepest = std::fs::canonicalize(deepest)
        .map_err(|e| format!("source: --root {}: {e}", deepest.display()))?;
    let canon_meta = std::fs::symlink_metadata(&canon_deepest)
        .map_err(|e| format!("source: --root {}: {e}", canon_deepest.display()))?;
    if (canon_meta.dev(), canon_meta.ino()) != (deepest_meta.dev(), deepest_meta.ino()) {
        return Err(format!(
            "source: --root {} changed during verification",
            p.display()
        ));
    }
    // When `p` already exists, forbid a world-writable immediate parent (e.g. `/tmp/root`).
    check_safe_ancestors("root", &canon_deepest, deepest == p)?;

    let tail = p
        .strip_prefix(deepest)
        .map_err(|_| format!("source: --root {}: invalid ancestor prefix", p.display()))?;
    Ok(if tail.as_os_str().is_empty() {
        canon_deepest
    } else {
        canon_deepest.join(tail)
    })
}

fn validate_dev_key_path(p: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    let raw = p
        .to_str()
        .ok_or_else(|| "source: --dev-key path is not valid UTF-8".to_string())?;
    validate_path_arg("--dev-key", raw)?;
    if !p.is_absolute() && !raw.contains('/') {
        return Err(format!(
            "source: --dev-key {raw:?}: must be an explicit path"
        ));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("source: --dev-key {raw:?}: '..' is not allowed"));
    }

    let meta = std::fs::symlink_metadata(p)
        .map_err(|e| format!("source: --dev-key {}: {e}", p.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "source: --dev-key {}: symlinks are not allowed",
            p.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "source: --dev-key {}: not a regular file",
            p.display()
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_DEV_KEY_BYTES {
        return Err(format!(
            "source: --dev-key {}: size must be 1..={MAX_DEV_KEY_BYTES} bytes",
            p.display()
        ));
    }
    let mode = meta.mode();
    if mode & 0o027 != 0 {
        return Err(format!(
            "source: --dev-key {}: private key permissions too broad (mode {:04o}; expected 0600 or 0400)",
            p.display(),
            mode & 0o7777
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 && meta.uid() != 0 {
        return Err(format!(
            "source: --dev-key {}: must be root-owned when invoked as root",
            p.display()
        ));
    }

    let canon = std::fs::canonicalize(p)
        .map_err(|e| format!("source: --dev-key {}: {e}", p.display()))?;
    let canon_meta = std::fs::symlink_metadata(&canon)
        .map_err(|e| format!("source: --dev-key {}: {e}", canon.display()))?;
    if !canon_meta.file_type().is_file()
        || (canon_meta.dev(), canon_meta.ino()) != (meta.dev(), meta.ino())
    {
        return Err(format!(
            "source: --dev-key {} changed during verification",
            p.display()
        ));
    }
    check_safe_ancestors("dev-key", &canon, true)?;
    Ok(canon)
}

#[allow(clippy::too_many_arguments)]
fn source_install_handoff(
    out_dir: &Path,
    release: &opifex_catalog::Release,
    signer_pem: &str,
    forbidden_dev_keys: &std::collections::HashSet<String>,
    expected_dev_tag: &str,
    root: &Path,
    sysroot: &Path,
    dev_key_path: Option<&Path>,
) -> Result<(), String> {
    let out_meta = std::fs::symlink_metadata(out_dir)
        .map_err(|e| format!("source: --install {}: {e}", out_dir.display()))?;
    if !out_meta.file_type().is_dir() {
        return Err(format!(
            "source: --install {}: output path is not a real directory",
            out_dir.display()
        ));
    }

    let manifest_bytes = opifex::content::read_regular_nofollow(
        &out_dir.join(opifex::content::MANIFEST),
        opifex::content::MAX_MANIFEST,
    )
    .map_err(|e| format!("source: --install: {e}"))?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| "source: --install: atrium.toml is not UTF-8".to_string())?;
    let manifest = portcullis_toml::Manifest::from_str(manifest_text)
        .map_err(|e| format!("source: --install: parse atrium.toml: {e:?}"))?;
    let report = portcullis_toml::validate(&manifest);
    if !report.is_ok() {
        return Err(format!(
            "source: --install: invalid atrium.toml: {}",
            report.errors.join("; ")
        ));
    }

    let sig_bytes = opifex::content::read_optional_regular_nofollow(
        &out_dir.join(opifex::content::SIG),
        opifex::content::MAX_SIG,
    )
    .map_err(|e| format!("source: --install: {e}"))?;

    if manifest.app.id == release.id {
        install_verified_match(
            out_dir,
            release,
            signer_pem,
            &manifest,
            &manifest_bytes,
            sig_bytes.as_deref(),
            root,
            sysroot,
        )
    } else if portcullis_trust::is_dev(&manifest.app.id) {
        install_diverged_dev(
            out_dir,
            release,
            forbidden_dev_keys,
            expected_dev_tag,
            &manifest,
            &manifest_bytes,
            sig_bytes.as_deref(),
            root,
            sysroot,
            dev_key_path,
        )
    } else {
        Err(format!(
            "source: --install refused: unexpected rebuilt id {:?} (expected {:?} or dev.{expected_dev_tag}.{})",
            manifest.app.id, release.id, release.id
        ))
    }
}

fn verify_staged_entry_regular(stage: &Path, entry: &str) -> Result<PathBuf, String> {
    let entry_path = stage.join(entry);
    let meta = std::fs::symlink_metadata(&entry_path)
        .map_err(|_| format!("manifest entry {entry:?} not found in bundle"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "manifest entry {entry:?} must be a regular file (not a symlink or directory)"
        ));
    }
    Ok(entry_path)
}

#[allow(clippy::too_many_arguments)]
fn install_verified_match(
    out_dir: &Path,
    release: &opifex_catalog::Release,
    signer_pem: &str,
    manifest: &portcullis_toml::Manifest,
    manifest_bytes: &[u8],
    sig_bytes: Option<&[u8]>,
    root: &Path,
    sysroot: &Path,
) -> Result<(), String> {
    if portcullis_trust::is_dev(&manifest.app.id) {
        return Err("source: --install refused: VerifiedMatch cannot have a dev. id".into());
    }
    let Some(sig_raw) = sig_bytes else {
        return Err(format!(
            "source: --install refused: rebuilt {} is missing {} (refusing unsigned install)",
            manifest.app.id,
            opifex::content::SIG
        ));
    };
    if manifest_bytes != release.manifest.as_bytes() || manifest.app.version != release.version {
        return Err(format!(
            "source: --install refused: rebuilt {} {} does not match verified catalog release manifest",
            manifest.app.id, manifest.app.version
        ));
    }
    let der = std::str::from_utf8(sig_raw)
        .ok()
        .and_then(|t| portcullis_sig::sig_from_base64(t.trim()).ok())
        .unwrap_or_else(|| sig_raw.to_vec());
    portcullis_sig::verify_one(manifest_bytes, &der, signer_pem).map_err(|e| {
        format!(
            "source: --install refused: {} signature does not verify against catalog signer ({e:?})",
            manifest.app.id
        )
    })?;
    if manifest
        .bundle
        .as_ref()
        .and_then(|b| b.content.as_deref())
        .is_none()
    {
        return Err(format!(
            "source: --install refused: {} has no signed content index",
            manifest.app.id
        ));
    }

    if root == Path::new(DEFAULT_ROOT)
        && (Path::new(opifex::proto::SOCKET).exists() || std::env::var_os("OPIFEX_SOCKET").is_some())
    {
        use std::os::unix::fs::MetadataExt;
        let pre = std::fs::symlink_metadata(out_dir)
            .map_err(|e| format!("source: --install {}: {e}", out_dir.display()))?;
        if pre.file_type().is_symlink() || !pre.file_type().is_dir() {
            return Err(format!(
                "source: --install {}: output path is not a real directory",
                out_dir.display()
            ));
        }
        let path = out_dir.canonicalize().map_err(|e| e.to_string())?;
        let post = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("source: --install {}: {e}", path.display()))?;
        if (post.dev(), post.ino()) != (pre.dev(), pre.ino()) {
            return Err(format!(
                "source: --install {}: output directory changed during verification",
                out_dir.display()
            ));
        }
        return ask_daemon(&[
            "side-load".into(),
            path.to_str().ok_or("invalid bundle path")?.into(),
        ]);
    }

    let _switch = legacy_lock(root)?;
    let trust = portcullis_trust::Trust::load();
    let opts = app::Opts {
        root,
        trust: &trust,
        allow_unsigned: false,
        require_content: true,
        catalog_key: Some(signer_pem),
    };
    let (staged_manifest, stage) = app::stage(out_dir, &opts)?;
    if !staged_manifest.shared_runtimes.is_empty() {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("shared runtime installation requires opifexd".into());
    }
    let id = staged_manifest.app.id.clone();
    if staged_manifest
        .bundle
        .as_ref()
        .and_then(|b| b.renderer.as_ref())
        .is_some()
    {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("renderer dependencies require the opifexd revision journal; use opifex side-load".into());
    }
    if root
        .join("apps")
        .join(&id)
        .join(opifex::revision::MARKER)
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("this app is managed by opifexd; use opifex side-load".into());
    }
    let entry = staged_manifest.entry();
    let added = match verify_staged_entry_regular(&stage, entry)
        .and_then(|entry_path| resolve_runtime(&entry_path, &stage, sysroot))
    {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    };
    let dest = match app::commit(root, &id, &stage) {
        Ok(d) => d,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    };
    println!(
        "opifex: installed verified rebuild {id} {} -> {} (publisher identity preserved)",
        staged_manifest.app.version,
        dest.display()
    );
    println!("opifex:   entry {entry}, {added} runtime file(s) resolved into the app tree");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn install_diverged_dev(
    out_dir: &Path,
    release: &opifex_catalog::Release,
    forbidden_dev_keys: &std::collections::HashSet<String>,
    expected_dev_tag: &str,
    manifest: &portcullis_toml::Manifest,
    manifest_bytes: &[u8],
    sig_bytes: Option<&[u8]>,
    root: &Path,
    sysroot: &Path,
    dev_key_path: Option<&Path>,
) -> Result<(), String> {
    use base64::Engine;
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let dev_id = &manifest.app.id;
    let expected_dev_id = format!("dev.{expected_dev_tag}.{}", release.id);
    if dev_id != &expected_dev_id
        || !portcullis_trust::is_dev(dev_id)
        || dev_id.starts_with("org.atrium.")
        || !portcullis_toml::validate::is_valid_app_id(dev_id)
    {
        return Err(format!(
            "source: --install refused: diverged bundle id {dev_id:?} does not match expected {expected_dev_id:?}"
        ));
    }
    if sig_bytes.is_some() {
        return Err(format!(
            "source: --install refused: diverged dev bundle {dev_id} unexpectedly carries {}",
            opifex::content::SIG
        ));
    }

    let Some(dev_key_path) = dev_key_path else {
        println!(
            "opifex: rebuild of {} {} diverged and was downgraded to {dev_id} (NOT installed under publisher identity).",
            release.id, release.version
        );
        println!(
            "opifex: unsigned dev bundle left at {}.",
            out_dir.display()
        );
        println!(
            "opifex: to sign with a local dev key and install as a dev. bundle, re-run with --install --dev-key <dev-key.pem> [--root <dir>]."
        );
        return Ok(());
    };

    // Dev builds may never hold system-only or restricted capabilities (homes.md §5.3, fabrica.md §4.4.2).
    let mut forbidden_caps: Vec<&str> = manifest.capabilities.system_only();
    forbidden_caps.extend(manifest.capabilities.restricted());
    forbidden_caps.sort();
    forbidden_caps.dedup();
    if !forbidden_caps.is_empty() {
        return Err(format!(
            "source: --install refused: dev bundle {dev_id} requests restricted/system capabilities ({})",
            forbidden_caps.join(", ")
        ));
    }
    if !manifest.shared_runtimes.is_empty() {
        return Err("source: --install refused: dev bundle cannot install shared runtimes".into());
    }
    if manifest
        .bundle
        .as_ref()
        .and_then(|b| b.renderer.as_ref())
        .is_some()
    {
        return Err("source: --install refused: dev bundle cannot install renderer dependencies".into());
    }

    let content_field = manifest
        .bundle
        .as_ref()
        .and_then(|b| b.content.as_deref())
        .ok_or_else(|| format!("source: --install refused: {dev_id} has no content index"))?;
    let want_digest = portcullis_toml::layer::content_digest(content_field).ok_or_else(|| {
        format!("source: --install refused: invalid [bundle].content {content_field:?}")
    })?;
    let (idx_bytes, entries) = opifex::content::read_index_bytes(out_dir, want_digest)?;

    portcullis_token::install();
    let key_bytes = opifex::content::read_regular_nofollow(dev_key_path, MAX_DEV_KEY_BYTES)
        .map_err(|e| format!("source: --dev-key: {e}"))?;
    let key_pem = std::str::from_utf8(&key_bytes)
        .map_err(|_| "source: --dev-key is not valid UTF-8".to_string())?;
    let dev_pub = portcullis_sig::public_pem(key_pem)
        .map_err(|e| format!("source: --dev-key: invalid key: {e:?}"))?;
    let dev_key_id = opifex_catalog::key_id(&dev_pub)
        .map_err(|e| format!("source: --dev-key: key id: {e}"))?;
    if forbidden_dev_keys.contains(&dev_key_id) {
        return Err(
            "source: --install refused: --dev-key must not be a catalog, root, platform, or publisher key".into(),
        );
    }

    let sig_der = portcullis_sig::sign(manifest_bytes, key_pem)
        .map_err(|e| format!("source: --dev-key sign failed: {e:?}"))?;
    portcullis_sig::verify_one(manifest_bytes, &sig_der, &dev_pub)
        .map_err(|e| format!("source: --dev-key signature self-check failed: {e:?}"))?;
    let sig_b64 = base64::engine::general_purpose::STANDARD.encode(&sig_der) + "\n";

    let _switch = legacy_lock(root)?;
    if root
        .join("apps")
        .join(dev_id)
        .join(opifex::revision::MARKER)
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        return Err(format!("{dev_id} is managed by opifexd"));
    }

    let staging = app::state(root).join("staging");
    std::fs::create_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    let mut rand_bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut rand_bytes))
        .map_err(|e| format!("source: /dev/urandom: {e}"))?;
    let stage = staging.join(format!("{dev_id}.{}", opifex_catalog::hex(&rand_bytes)));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|e| format!("{}: {e}", stage.display()))?;

    let stage_res = (|| -> Result<usize, String> {
        opifex::content::place(out_dir, &stage, &entries)?;
        opifex::content::write_top_verified(
            &stage,
            manifest_bytes,
            Some(sig_b64.as_bytes()),
            Some(&idx_bytes),
        )?;
        if opifex::content::read_regular_nofollow(
            &stage.join(opifex::content::MANIFEST),
            opifex::content::MAX_MANIFEST,
        )? != manifest_bytes
        {
            return Err("staged dev manifest differs from signed manifest".into());
        }
        if opifex::content::read_regular_nofollow(
            &stage.join(opifex::content::CONTENT_INDEX),
            opifex::content::MAX_INDEX,
        )? != idx_bytes
        {
            return Err("staged dev content index differs from verified index".into());
        }
        if opifex::content::read_regular_nofollow(
            &stage.join(opifex::content::SIG),
            opifex::content::MAX_SIG,
        )? != sig_b64.as_bytes()
        {
            return Err("staged dev signature differs from generated signature".into());
        }
        if stage.join(opifex::revision::MARKER).symlink_metadata().is_ok() {
            return Err("the revision marker is reserved for opifexd".into());
        }
        let entry = manifest.entry();
        let entry_path = verify_staged_entry_regular(&stage, entry)?;
        let added = resolve_runtime(&entry_path, &stage, sysroot)?;
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", stage.display()))?;
        Ok(added)
    })();

    let added = match stage_res {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    };

    let out_sig = out_dir.join(opifex::content::SIG);
    match std::fs::symlink_metadata(&out_sig) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(format!(
                "source: --install refused: {} already exists before commit",
                out_sig.display()
            ));
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(format!("source: stat {}: {e}", out_sig.display()));
        }
    }

    // Commit staged dev bundle first (cleaning up stage on any error), then
    // persist the dev signature alongside --out/atrium.toml via O_EXCL | O_NOFOLLOW.
    let dest = match app::commit(root, dev_id, &stage) {
        Ok(d) => d,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    };

    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&out_sig)
        .and_then(|mut f| {
            f.write_all(sig_b64.as_bytes())?;
            f.sync_all()
        })
        .map_err(|e| format!("source: write {}: {e}", out_sig.display()))?;

    println!(
        "opifex: signed with dev key and installed diverged dev bundle {dev_id} -> {}",
        dest.display()
    );
    println!(
        "opifex:   entry {}, {added} runtime file(s) resolved into the dev app tree",
        manifest.entry()
    );
    Ok(())
}

fn write_temp_release(release: &opifex_catalog::Release) -> Result<TempReleaseFile, String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let release_toml =
        toml::to_string(release).map_err(|e| format!("source: serialize release: {e}"))?;
    if release_toml.len() > MAX_RELEASE_TOML_BYTES {
        return Err(format!(
            "source: serialized release exceeds {MAX_RELEASE_TOML_BYTES} byte limit"
        ));
    }

    let mut rand_bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut rand_bytes))
        .map_err(|e| format!("source: /dev/urandom: {e}"))?;

    let dir = std::env::temp_dir().join(format!(
        "opifex-source-{}",
        opifex_catalog::hex(&rand_bytes)
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("source: create private temp dir: {e}"))?;

    let tmp = TempReleaseFile {
        file: dir.join("release.toml"),
        dir,
    };
    std::fs::set_permissions(&tmp.dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("source: chmod temp dir: {e}"))?;

    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp.file)
        .map_err(|e| format!("source: create release temp file: {e}"))?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("source: chmod release temp file: {e}"))?;
    f.write_all(release_toml.as_bytes())
        .map_err(|e| format!("source: write release temp file: {e}"))?;
    f.sync_all()
        .map_err(|e| format!("source: sync release temp file: {e}"))?;
    drop(f);

    Ok(tmp)
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[test]
    fn check_ancestor_mode_enforces_root_ownership_and_sticky_rules_at_every_depth() {
        let target = Path::new("/tmp/u/sub/fabrica");
        let anc_u = Path::new("/tmp/u");
        let anc_tmp = Path::new("/tmp");
        let anc_bin = Path::new("/usr/local/bin");

        // Attack 1 (root): non-root owner at depth 0 refused even when forbid_sticky == false.
        let err = check_ancestor_mode("fabrica", target, anc_u, 0, 1001, 0o755, 0, false).unwrap_err();
        assert!(err.contains("must be root-owned"), "got: {err}");

        // Attack 2 (root): non-root owner at depth >= 1 refused even when forbid_sticky == true.
        let err = check_ancestor_mode("jaild-socket", target, anc_u, 1, 1001, 0o755, 0, true).unwrap_err();
        assert!(err.contains("must be root-owned"), "got: {err}");

        // Attack 3 (root): group-writable non-sticky ancestor refused at depth 0 and depth >= 1.
        let err = check_ancestor_mode("fabrica", target, anc_u, 1, 0, 0o775, 0, true).unwrap_err();
        assert!(err.contains("group-writable"), "got: {err}");

        // Attack 4: sticky world-writable `/tmp` at depth 0 refused for both root and non-root (forbid_sticky = true).
        let err = check_ancestor_mode("fabrica", Path::new("/tmp/fabrica"), anc_tmp, 0, 0, 0o1777, 0, true).unwrap_err();
        assert!(err.contains("world-writable"), "got: {err}");
        let err = check_ancestor_mode("fetch-cmd", Path::new("/tmp/fetch"), anc_tmp, 0, 0, 0o1777, 1000, true).unwrap_err();
        assert!(err.contains("world-writable"), "got: {err}");

        // Non-sticky world-writable ancestor refused at any depth.
        let err = check_ancestor_mode("fabrica", target, anc_u, 2, 0, 0o777, 1000, true).unwrap_err();
        assert!(err.contains("world-writable"), "got: {err}");

        // Legitimate root-owned `/usr/local/bin` (0755) passes for both root and non-root.
        assert!(check_ancestor_mode("fabrica", Path::new("/usr/local/bin/fabrica"), anc_bin, 0, 0, 0o755, 0, true).is_ok());
        assert!(check_ancestor_mode("fabrica", Path::new("/usr/local/bin/fabrica"), anc_bin, 0, 0, 0o755, 1000, true).is_ok());

        // Legitimate sticky root-owned `/tmp` at depth >= 1 (above a root-owned 0700 dir) passes.
        assert!(check_ancestor_mode("dev-key", target, anc_tmp, 1, 0, 0o1777, 0, true).is_ok());
        assert!(check_ancestor_mode("dev-key", target, anc_tmp, 1, 0, 0o1777, 1000, true).is_ok());
    }
}


