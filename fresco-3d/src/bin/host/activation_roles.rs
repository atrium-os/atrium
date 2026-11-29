//! Commission the private second-run clone and verify the launcher's real
//! peer roles via Fresco's normal activation endpoint.
use super::Result;
use aqueduct::{envelope, flag, Header, CLASS_DISPLAY};
use fresco_protocol::activation::{self, purpose, refusal, Consume, ConsumeResult};
use std::{fs, os::unix::net::UnixStream, path::Path, time::Duration};
use toml_edit::{DocumentMut, Table, Value};

const SHIPPED: &str = include_str!("../../../../frescod/etc/services.d/40-atrium-frescod.toml");
const DB_FILES: [&str; 4] = [
    "/etc/pwd.db",
    "/etc/spwd.db",
    "/etc/passwd",
    "/etc/master.passwd",
];

fn key<'a>(t: &'a Table, name: &str) -> Option<&'a str> {
    t.get(name)?.as_str()
}

fn declarations() -> Result<Vec<Table>> {
    let doc = SHIPPED.parse::<DocumentMut>()?;
    let env = doc["exec"]["env"]
        .as_array_of_tables()
        .ok_or("shipped Fresco environment missing")?;
    let rows: Vec<_> = env
        .iter()
        .filter(|t| key(t, "key").is_some_and(|k| k.starts_with("FRESCOD_PEER_")))
        .cloned()
        .collect();
    let names: std::collections::BTreeSet<_> = rows.iter().filter_map(|r| key(r, "key")).collect();
    let expected = [
        "SOURCE",
        "PORTCULLIS_UID",
        "LIMEN_UID",
        "FORUM_UID",
        "TABULA_UID",
        "SHARE_UID",
        "PRAECO_UID",
        "ARCA_UI_UID",
        "SIGILLUM_UI_UID",
        "FENESTRA_UID",
    ];
    if rows.len() != expected.len()
        || !expected
            .iter()
            .all(|n| names.contains(format!("FRESCOD_PEER_{n}").as_str()))
    {
        return Err("incomplete shipped identity declarations".into());
    }
    Ok(rows)
}

fn remove_public_db(doc: &mut DocumentMut) -> Result<()> {
    let mounts = doc
        .get_mut("mounts")
        .and_then(|v| v.as_array_of_tables_mut())
        .ok_or("missing compositor mounts")?;
    let mut public_count = 0;
    for mount in mounts.iter() {
        let src = key(mount, "source").ok_or("no mount source")?;
        let dst = key(mount, "dest")
            .ok_or("no mount destination")?
            .trim_start_matches('/');
        if src == "/etc/pwd.db"
            && dst == "etc/pwd.db"
            && key(mount, "kind") == Some("ro_nullfs")
            && mount.len() == 3
        {
            public_count += 1;
        } else if DB_FILES.contains(&src)
            || ["/", "/etc"].contains(&src)
            || dst == "etc"
            || DB_FILES.iter().any(|p| dst == p.trim_start_matches('/'))
        {
            return Err("conflicting account database mount".into());
        }
    }
    if public_count > 1 {
        return Err("duplicate public account database mount".into());
    }
    mounts.retain(|m| key(m, "source") != Some("/etc/pwd.db"));
    Ok(())
}

fn migrate_limen(source: &str) -> Result<String> {
    let mut doc = source.parse::<DocumentMut>()?;
    if doc.get("name").and_then(|v| v.as_str()) != Some("atrium-limend")
        || doc.get("path").and_then(|v| v.as_str()) != Some("/var/lib/atrium/jails/limend")
        || doc
            .get("exec")
            .and_then(|v| v.get("path"))
            .and_then(|v| v.as_str())
            != Some("/usr/local/bin/atrium-limend")
    {
        return Err("unexpected Limen service identity".into());
    }
    remove_public_db(&mut doc)?;
    Ok(doc.to_string())
}

fn migrate(service: &str, policy: &str) -> Result<(String, String)> {
    let mut doc = service.parse::<DocumentMut>()?;
    if doc.get("name").and_then(|v| v.as_str()) != Some("atrium-frescod")
        || doc.get("path").and_then(|v| v.as_str()) != Some("/var/lib/atrium/jails/frescod")
    {
        return Err("unexpected service identity".into());
    }
    remove_public_db(&mut doc)?;
    let env = doc
        .get_mut("exec")
        .and_then(|v| v.get_mut("env"))
        .and_then(|v| v.as_array_of_tables_mut())
        .ok_or("missing exec environment")?;
    let rows = declarations()?;
    let mut legacy_fenestra = 0;
    for t in env.iter() {
        let k = key(t, "key").ok_or("bad environment key")?;
        if k == "FRESCOD_FENESTRA_UIDS" {
            legacy_fenestra += 1;
            if legacy_fenestra > 1 || t.len() != 2 || key(t, "value") != Some("65057") {
                return Err("unexpected legacy Fenestra admission".into());
            }
        }
        if [
            "FRESCOD_SLOT_UIDS",
            "FRESCOD_FORUM_UID",
            "FRESCOD_ACTIVATION_UIDS",
            "FRESCOD_SHEET_UIDS",
        ]
        .contains(&k)
        {
            return Err("legacy role override on production manifest".into());
        }
        if k.starts_with("FRESCOD_PEER_") && !rows.iter().any(|r| key(r, "key") == Some(k)) {
            return Err("unknown peer identity declaration".into());
        }
    }
    env.retain(|r| key(r, "key") != Some("FRESCOD_FENESTRA_UIDS"));
    let mut policy = policy.parse::<DocumentMut>()?;
    // This viewport uses only the ordinary, read-only display socket grant.
    let ro_paths = policy
        .get_mut("mount_sources")
        .and_then(|t| t.get_mut("ro_paths"))
        .and_then(|a| a.as_array_mut())
        .ok_or("missing read-only mount policy")?;
    let socket = "/atrium/sockets/fresco";
    match ro_paths
        .iter()
        .filter(|v| v.as_str() == Some(socket))
        .count()
    {
        0 => {
            let mut item = Value::from(socket);
            item.decor_mut().set_prefix("\n    ");
            ro_paths.insert_formatted(0, item);
        }
        1 => (),
        _ => return Err("duplicate ordinary socket policy".into()),
    }
    let allowed = policy
        .get_mut("env")
        .and_then(|v| v.get_mut("allowed_keys"))
        .and_then(|v| v.as_array_mut())
        .ok_or("missing allowed_keys")?;
    for mut row in rows {
        let name = key(&row, "key").ok_or("missing canonical key")?.to_owned();
        let mut existing = env.iter().filter(|e| key(e, "key") == Some(&name));
        if let Some(t) = existing.next() {
            let fields = |v: &Table| -> Result<toml::Table> { Ok(toml::from_str(&v.to_string())?) };
            if existing.next().is_some() || fields(t)? != fields(&row)? {
                return Err(format!("conflicting {name}").into());
            }
        } else {
            drop(existing);
            row.set_position(usize::MAX);
            env.push(row);
        }
        let count = allowed.iter().filter(|v| v.as_str() == Some(&name)).count();
        if count > 1 {
            return Err(format!("duplicate policy key {name}").into());
        }
        if count == 0 {
            allowed.push(name);
        }
    }
    Ok((doc.to_string(), policy.to_string()))
}

fn consume_as(account: &str, expected_uid: u32, expected_gid: u32) -> Result<()> {
    // SAFETY: credential queries have no pointer arguments and cannot fail.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid != expected_uid || euid != expected_uid {
        return Err("probe credential mismatch".into());
    }
    // chroot -G intentionally gives the probe only this account's primary group.
    let mut groups = [0; 1];
    // SAFETY: groups has room for the one gid supplied by the launcher.
    let (gid, egid, count) = unsafe {
        (
            libc::getgid(),
            libc::getegid(),
            libc::getgroups(1, groups.as_mut_ptr()),
        )
    };
    if gid != expected_gid || egid != gid || count < 0 || (count == 1 && groups[0] != gid) {
        return Err("probe group credentials mismatch".into());
    }
    let permitted: &[u8] = match account {
        "root" => &[
            purpose::OPEN,
            purpose::CONSOLE,
            purpose::APPROVE,
            purpose::LINK,
        ],
        "_limen" => &[purpose::SHOW],
        "_tabula" => &[purpose::COPY, purpose::PASTE, purpose::DRAG, purpose::DROP],
        "_share" => &[purpose::SHARE],
        "_praeco" => &[purpose::ACTION],
        "_arca-ui" => &[purpose::FILL, purpose::APPROVE],
        "_sigillum-ui" => &[purpose::IDENTITY],
        "_forum" | "_fenestra" | "atriumdev" => &[],
        _ => return Err("unexpected probe identity".into()),
    };
    let mut conn = UnixStream::connect("/atrium/sockets/fresco-activation/fresco-activation.sock")?;
    conn.set_read_timeout(Some(Duration::from_secs(4)))?;
    conn.set_write_timeout(Some(Duration::from_secs(4)))?;
    for p in 1..=purpose::SHOW {
        // Zero is the protocol's reserved absent token. A permitted purpose
        // reaches token lookup; an unrelated purpose is rejected before it.
        let req = fresco_protocol::encode(&Consume {
            token: activation::NONE,
            presenter_uid: u32::MAX,
            purpose: p,
        })?;
        envelope::write_message(
            &mut conn,
            Header::new(
                CLASS_DISPLAY,
                activation::op::CONSUME,
                flag::RESPONSE_EXPECTED,
                req.len().try_into()?,
            ),
            &req,
        )?;
        let mut buf = [0u8; 128];
        let (h, b) = envelope::read_message(&mut conn, &mut buf)?;
        if h.opcode_class != CLASS_DISPLAY
            || h.op != activation::op::CONSUME
            || h.flags != flag::IS_RESPONSE
        {
            return Err("invalid consume reply".into());
        }
        let expected = if permitted.contains(&p) {
            refusal::UNKNOWN
        } else {
            refusal::NOT_ALLOWED
        };
        if fresco_3d::decode_exact::<ConsumeResult>(b)?
            != (ConsumeResult::Refused { reason: expected })
        {
            return Err(
                format!("role {account} uid {uid} unexpected permission for purpose {p}").into(),
            );
        }
    }
    println!("FRESCO_ROLE_SPEND_OK account={account} uid={uid} permitted={permitted:?} checked=14");
    Ok(())
}

pub(super) fn run(args: &[String]) -> Result<()> {
    match args {
        [cmd, source, dest] if cmd == "migrate-limen" => {
            fs::write(dest, migrate_limen(&fs::read_to_string(source)?)?)?;
        }
        [cmd, service, policy, new_service, new_policy] if cmd == "migrate" => {
            let (s, p) = migrate(&fs::read_to_string(service)?, &fs::read_to_string(policy)?)?;
            fs::write(new_service, s)?;
            fs::write(new_policy, p)?;
        }
        [cmd] if cmd == "declarations" => {
            for row in declarations()? {
                if let (Some(k), Some(a)) = (key(&row, "key"), key(&row, "account")) {
                    println!(
                        "{k} {a} {}",
                        if row.get("optional").and_then(|v| v.as_bool()) == Some(true) {
                            "optional"
                        } else {
                            "required"
                        }
                    );
                }
            }
        }
        [cmd] if cmd == "namespace" => {
            for path in DB_FILES {
                match fs::symlink_metadata(Path::new(path)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        println!("FRESCO_JAIL_PATH_ABSENT {path}")
                    }
                    _ => {
                        return Err(
                            format!("account file visible or lookup failed at {path}").into()
                        )
                    }
                }
            }
        }
        [cmd, account, uid, gid] if cmd == "consume" => {
            consume_as(account, uid.parse()?, gid.parse()?)?
        }
        _ => {
            return Err("expected --activation-roles migrate|declarations|namespace|consume".into())
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upgrades_an_old_daily_profile_without_changing_its_seat() {
        let old = r#"
name = "atrium-frescod"
path = "/var/lib/atrium/jails/frescod"
[[mounts]]
source = "/etc/pwd.db"
dest = "etc/pwd.db"
kind = "ro_nullfs"
[[mounts]]
source = "/usr/lib"
dest = "usr/lib"
kind = "ro_nullfs"
[[exec.env]]
key = "FRESCOD_FENESTRA_UIDS"
value = "65057"
[[exec.env]]
key = "FRESCOD_HEADLESS_OUTPUTS"
value = "800x600"
"#;
        let policy =
            "[mount_sources]\nro_paths = [\n    \"/etc/pwd.db\",\n]\n[env]\nallowed_keys=[]\n";
        let (service, policy) = migrate(old, policy).unwrap();
        let parsed: toml::Value = toml::from_str(&service).unwrap();
        assert_eq!(parsed["mounts"].as_array().unwrap().len(), 1);
        let env = parsed["exec"]["env"].as_array().unwrap();
        assert_eq!(env.len(), 11);
        assert!(env
            .iter()
            .any(|v| v["key"].as_str() == Some("FRESCOD_PEER_FENESTRA_UID")
                && v["account"].as_str() == Some("_fenestra")));
        assert!(env
            .iter()
            .any(|v| v["key"].as_str() == Some("FRESCOD_HEADLESS_OUTPUTS")
                && v["value"].as_str() == Some("800x600")));
        assert!(policy.contains("\n    \"/atrium/sockets/fresco\",\n"));
        assert!(migrate(&old.replace("65057", "0,65057"), &policy).is_err());
        assert_eq!(migrate(&service, &policy).unwrap(), (service, policy));
    }

    #[test]
    fn limen_migration_only_removes_the_exact_public_mount() {
        let base = "name='atrium-limend'\npath='/var/lib/atrium/jails/limend'\n[exec]\npath='/usr/local/bin/atrium-limend'\n[[mounts]]\nsource='/etc/atrium'\ndest='etc/atrium'\nkind='ro_nullfs'\n";
        let legacy = format!(
            "{base}[[mounts]]\nsource='/etc/pwd.db'\ndest='etc/pwd.db'\nkind='ro_nullfs'\n"
        );
        assert_eq!(migrate_limen(&legacy).unwrap(), base);
        assert_eq!(migrate_limen(base).unwrap(), base);
        assert!(migrate_limen(&legacy.replace("'/etc/pwd.db'", "'/etc/master.passwd'")).is_err());
    }

    #[test]
    fn migration_is_narrow_and_repeatable() {
        let legacy=format!("{}\n[[mounts]]\nsource='/etc/pwd.db'\ndest='etc/pwd.db'\nkind='ro_nullfs'\n[[exec.env]]\nkey='FRESCOD_GPU_SOCK'\nvalue='/seat/gpu'\n",SHIPPED);
        let policy = "[mount_sources]\nro_paths=['/etc/pwd.db']\n[env]\nallowed_keys=['BASE']\n[other]\nextra=42\n";
        let (s, p) = migrate(&legacy, policy).unwrap();
        assert!(!s.contains("source='/etc/pwd.db'"));
        assert!(s.contains("value='/seat/gpu'"));
        assert!(p.contains("extra=42"));
        assert_eq!(migrate(&s, &p).unwrap(), (s, p));
        assert!(migrate(&legacy.replace("ro_nullfs'", "rw_nullfs'"), policy).is_err());
        assert!(migrate(
            &legacy.replace("account = \"_limen\"", "account = \"root\""),
            policy
        )
        .is_err());
    }
}
