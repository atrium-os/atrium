use super::*;

struct Keys { sk: String, pk: String }

fn key(seed: u8) -> Keys {
    let (sk, pk) = portcullis_sig::new_key([seed; 32]).unwrap();
    Keys { sk, pk }
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opifex-catalog-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

const NOW: u64 = 1_800_000_000;

fn root_text(r: &[&Keys], cat: &Keys, plat: &Keys, version: u64) -> String {
    let mut s = format!("schema = \"{ROOT_SCHEMA}\"\nname = \"Atrium\"\nversion = {version}\nexpires = {}\nthreshold = 2\n", NOW + 1_000_000);
    for k in r {
        s += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n", k.pk);
    }
    s += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n", cat.pk);
    s += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"layer\", \"font\"]\n", plat.pk);
    s
}

struct World { dir: PathBuf, roots: Vec<Keys>, cat: Keys, plat: Keys }

fn world(tag: &str) -> World {
    let dir = tmp(tag);
    let roots = vec![key(1), key(2), key(3)];
    let (cat, plat) = (key(4), key(5));
    let text = root_text(&[&roots[0], &roots[1], &roots[2]], &cat, &plat, 1);
    let sigs = sign_root(&text, &roots[0].sk, &roots[0].pk).unwrap() + &sign_root(&text, &roots[1].sk, &roots[1].pk).unwrap();
    fs::create_dir_all(dir.join("cat")).unwrap();
    fs::write(dir.join("cat").join(ROOT), &text).unwrap();
    fs::write(dir.join("cat").join(ROOT_SIG), sigs).unwrap();
    World { dir, roots, cat, plat }
}

fn app_manifest(id: &str, version: &str) -> String {
    format!("[app]\nid = \"{id}\"\nname = \"X\"\nversion = \"{version}\"\nentry = \"bin/x\"\n\n[bundle]\ncontent = \"sha256:{}\"\n", "ab".repeat(32))
}

fn release(_w: &World, id: &str, version: &str, signer: &Keys) -> Entry {
    let manifest = app_manifest(id, version);
    let sig = b64(&portcullis_sig::sign(manifest.as_bytes(), &signer.sk).unwrap());
    Entry { kind: "release".into(), time: NOW, yank: None, locations: None, publisher: None, klp: None, os_release: None, release: Some(Release {
        id: id.into(), version: version.into(), arch: "aarch64".into(), kind: "app".into(),
        signer: key_id(&signer.pk).unwrap(), manifest, sig, archive_sha256: "cd".repeat(32), archive_size: 10,
        urls: vec![format!("https://example.org/{id}-{version}.insula")], publisher: String::new(),
        cas_index_sha256: String::new(), cas_index_size: 0, cas_urls: Vec::new(), source: None }) }
}

fn fetcher(dir: PathBuf) -> impl Fn(&str) -> Result<Vec<u8>, String> {
    move |p: &str| fs::read(dir.join(p)).map_err(|e| format!("{p}: {e}"))
}

fn client(w: &World) -> Client {
    let text = fs::read_to_string(w.dir.join("cat").join(ROOT)).unwrap();
    Client::init(&w.dir.join("state"), &text).unwrap()
}

#[test]
fn merkle_known_values() {
    // RFC 6962 shape: a 3-leaf tree is node(node(a,b), c).
    let (a, b, c) = (leaf_hash(b"a"), leaf_hash(b"b"), leaf_hash(b"c"));
    assert_eq!(tree_hash(&[a, b, c]), node(&node(&a, &b), &c));
    assert_eq!(tree_hash(&[]), <[u8; 32]>::from(Sha256::digest(b"")));
}

#[test]
fn publish_and_sync_across_bundles() {
    let w = world("sync");
    let log = Log::open(&w.dir.join("cat"));
    // 300 releases: one full bundle and a partial one.
    let first: Vec<Entry> = (0..200).map(|i| release(&w, "org.atrium.a", &format!("1.{i}"), &w.plat)).collect();
    log.append(&first).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let c = client(&w);
    let l = c.update(&fetcher(w.dir.join("cat")), NOW).unwrap();
    assert_eq!(l.size, 200);
    let more: Vec<Entry> = (200..300).map(|i| release(&w, "org.atrium.a", &format!("1.{i}"), &w.plat)).collect();
    log.append(&more).unwrap();
    assert!(w.dir.join("cat/entries/000000").is_file() && w.dir.join("cat/entries/000001.p44").is_file());
    assert!(!w.dir.join("cat/entries/000000.p200").exists());
    log.sign_head(&w.cat.sk, NOW + 10, 14).unwrap();
    let l = c.update(&fetcher(w.dir.join("cat")), NOW + 10).unwrap();
    assert_eq!(l.size, 300);
    assert_eq!(l.latest("org.atrium.a", "aarch64").unwrap().version, "1.299");
    // Yank the newest; latest steps back.
    log.append(&[yank_entry("org.atrium.a", "1.299", "broken", &w.plat.sk, &w.plat.pk, NOW).unwrap()]).unwrap();
    log.sign_head(&w.cat.sk, NOW + 20, 14).unwrap();
    let l = c.update(&fetcher(w.dir.join("cat")), NOW + 20).unwrap();
    assert_eq!(l.latest("org.atrium.a", "aarch64").unwrap().version, "1.298");
}

#[test]
fn publishing_refuses() {
    let w = world("pubrefuse");
    let log = Log::open(&w.dir.join("cat"));
    let stranger = key(9);
    assert!(log.append(&[release(&w, "org.atrium.a", "1", &stranger)]).unwrap_err().contains("not in"));
    assert!(log.append(&[release(&w, "com.evil.a", "1", &w.plat)]).unwrap_err().contains("prefixes"));
    let mut e = release(&w, "org.atrium.a", "1", &w.plat);
    e.release.as_mut().unwrap().manifest = app_manifest("org.atrium.a", "2");
    assert!(log.append(&[e]).unwrap_err().contains("not signed"));
    log.append(&[release(&w, "org.atrium.a", "1", &w.plat)]).unwrap();
    assert!(log.append(&[release(&w, "org.atrium.a", "1", &w.plat)]).unwrap_err().contains("already"));
    assert!(log.sign_head(&w.plat.sk, NOW, 14).unwrap_err().contains("catalog key"));
}

#[test]
fn client_refuses_tampering() {
    let w = world("tamper");
    let cat = w.dir.join("cat");
    let log = Log::open(&cat);
    log.append(&[release(&w, "org.atrium.a", "1", &w.plat), release(&w, "org.atrium.b", "1", &w.plat)]).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let c = client(&w);
    c.update(&fetcher(cat.clone()), NOW).unwrap();

    // Expired head (a frozen catalog).
    assert!(c.update(&fetcher(cat.clone()), NOW + 15 * 86400).unwrap_err().contains("expired"));
    // A head signed by someone else.
    fs::write(cat.join(HEAD_SIG), b64(&portcullis_sig::sign(fs::read(cat.join(HEAD)).unwrap().as_slice(), &w.plat.sk).unwrap())).unwrap();
    assert!(c.update(&fetcher(cat.clone()), NOW).unwrap_err().contains("catalog key"));
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();

    // History rewritten: replace entry 0 and re-sign the head (a stolen catalog key).
    let bytes = encode_bundle(&[release(&w, "org.atrium.a", "9", &w.plat).bytes(), release(&w, "org.atrium.b", "1", &w.plat).bytes()]);
    fs::write(cat.join("entries/000000.p2"), bytes).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    assert!(c.update(&fetcher(cat.clone()), NOW).unwrap_err().contains("history rewritten"));

    // A forged release slipped in with a valid head (stolen catalog key, no platform key).
    let w2 = world("tamper2");
    let cat2 = w2.dir.join("cat");
    let log2 = Log::open(&cat2);
    log2.append(&[release(&w2, "org.atrium.a", "1", &w2.plat)]).unwrap();
    log2.sign_head(&w2.cat.sk, NOW, 14).unwrap();
    let c2 = client(&w2);
    c2.update(&fetcher(cat2.clone()), NOW).unwrap();
    let mut forged = release(&w2, "org.atrium.a", "2", &w2.plat);
    forged.release.as_mut().unwrap().manifest = app_manifest("org.atrium.a", "3");
    let all = vec![release(&w2, "org.atrium.a", "1", &w2.plat).bytes(), forged.bytes()];
    fs::write(cat2.join("entries/000000.p2"), encode_bundle(&all)).unwrap();
    let _ = fs::remove_file(cat2.join("entries/000000.p1"));
    log2.sign_head(&w2.cat.sk, NOW, 14).unwrap();
    assert!(c2.update(&fetcher(cat2.clone()), NOW).unwrap_err().contains("not signed"));
    // State unchanged after every refusal.
    assert_eq!(c2.local().unwrap().size, 1);
}

#[test]
fn root_rotation_needs_old_and_new_thresholds() {
    let w = world("rotate");
    let cat = w.dir.join("cat");
    let log = Log::open(&cat);
    log.append(&[release(&w, "org.atrium.a", "1", &w.plat)]).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let c = client(&w);
    c.update(&fetcher(cat.clone()), NOW).unwrap();
    // A new catalog key, v2, signed by only one old root key: refused.
    let cat2 = key(6);
    let text = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &cat2, &w.plat, 2);
    fs::write(cat.join(ROOT), &text).unwrap();
    fs::write(cat.join(ROOT_SIG), sign_root(&text, &w.roots[0].sk, &w.roots[0].pk).unwrap()).unwrap();
    log.sign_head(&cat2.sk, NOW, 14).unwrap();
    assert!(c.update(&fetcher(cat.clone()), NOW).unwrap_err().contains("current root keys"));
    // Two of them: accepted, and pinned.
    let sigs = sign_root(&text, &w.roots[0].sk, &w.roots[0].pk).unwrap() + &sign_root(&text, &w.roots[2].sk, &w.roots[2].pk).unwrap();
    fs::write(cat.join(ROOT_SIG), sigs).unwrap();
    c.update(&fetcher(cat.clone()), NOW).unwrap();
    assert_eq!(c.root().unwrap().version, 2);
    // Rolling back to v1 isn't possible: the pinned root is v2 now.
    assert!(Root::parse(&root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &w.plat, 1)).is_ok());
    assert!(c.root().unwrap().accept_next(&fs::read_to_string(cat.join(ROOT)).unwrap(), "", NOW).is_err());
}

#[test]
fn versions() {
    use std::cmp::Ordering::*;
    assert_eq!(version_cmp("1.10", "1.9"), Greater);
    assert_eq!(version_cmp("1.0", "1"), Equal);
    assert_eq!(version_cmp("2.0.1", "2.0.0"), Greater);
}

// ── C7: third-party catalogs and publisher records ──────────────────────────

/// A third-party catalog: root keys and a catalog key, no platform key.
fn third_world(tag: &str) -> World {
    let w = world(tag);
    let text = fs::read_to_string(w.dir.join("cat").join(ROOT)).unwrap();
    // Drop the platform key (the last [[key]] block) and rename.
    let last = text.rfind("\n[[key]]").unwrap();
    let text = text[..last].replace("name = \"Atrium\"", "name = \"Example\"") + "\n";
    let sigs = sign_root(&text, &w.roots[0].sk, &w.roots[0].pk).unwrap() + &sign_root(&text, &w.roots[1].sk, &w.roots[1].pk).unwrap();
    fs::write(w.dir.join("cat").join(ROOT), &text).unwrap();
    fs::write(w.dir.join("cat").join(ROOT_SIG), sigs).unwrap();
    w
}

fn pub_entry(action: &str, id: &str, domains: &[&str], kinds: &[&str], key: &Keys, signers: &[&Keys]) -> Entry {
    let mut p = publisher::PublisherEntry {
        id: id.into(), action: action.into(), name: "Example Ltd".into(),
        domains: domains.iter().map(|d| d.to_string()).collect(), kinds: kinds.iter().map(|d| d.to_string()).collect(),
        devices: false, key: key.pk.clone(), sigs: Vec::new() };
    for s in signers {
        p.sign_with(&s.sk, &s.pk).unwrap();
    }
    p.entry(NOW)
}

fn pub_release(w: &World, id: &str, version: &str, signer: &Keys, publisher: &str) -> Entry {
    let mut e = release(w, id, version, signer);
    e.release.as_mut().unwrap().publisher = publisher.into();
    e
}

#[test]
fn third_party_publisher_lifecycle() {
    let w = third_world("pubs");
    let cat = w.dir.join("cat");
    let log = Log::third_party(&cat);
    let (k1, k2, k3) = (key(20), key(21), key(22));
    let id = publisher::publisher_id(&k1.pk).unwrap();
    assert!(id.starts_with("pub:") && id.len() == 20);

    // Register, publish under the proven prefix.
    log.append(&[pub_entry("register", &id, &["example.com"], &["app"], &k1, &[&k1])]).unwrap();
    log.append(&[pub_release(&w, "com.example.weather", "1.0", &k1, &id)]).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let text = fs::read_to_string(cat.join(ROOT)).unwrap();
    let c = Client::init(&w.dir.join("state"), &text).unwrap();
    let c = Client::third_party(&c.dir);
    let l = c.update(&fetcher(cat.clone()), NOW).unwrap();
    assert_eq!(l.publishers.len(), 1);
    assert_eq!(l.publishers[0].prefixes, vec!["com.example.".to_string()]);
    assert_eq!(l.latest("com.example.weather", "aarch64").unwrap().publisher, id);

    // Outside its prefix, unknown publisher, not its key, no publisher at all.
    assert!(log.append(&[pub_release(&w, "com.other.x", "1", &k1, &id)]).unwrap_err().contains("prefixes"));
    assert!(log.append(&[pub_release(&w, "com.example.x", "1", &k1, "pub:0000000000000000")]).unwrap_err().contains("not registered"));
    assert!(log.append(&[pub_release(&w, "com.example.x", "1", &k2, &id)]).unwrap_err().contains("current key"));
    assert!(log.append(&[release(&w, "com.example.x", "1", &k1)]).unwrap_err().contains("publisher records"));

    // Rotation needs the old and the new key; afterwards the old key is refused.
    assert!(log.append(&[pub_entry("rotate", &id, &["example.com"], &["app"], &k2, &[&k2])]).unwrap_err().contains("old and the new"));
    log.append(&[pub_entry("rotate", &id, &["example.com"], &["app"], &k2, &[&k1, &k2])]).unwrap();
    assert!(log.append(&[pub_release(&w, "com.example.weather", "1.1", &k1, &id)]).unwrap_err().contains("current key"));
    log.append(&[pub_release(&w, "com.example.weather", "1.1", &k2, &id)]).unwrap();
    // A past key can't come back.
    assert!(log.append(&[pub_entry("rotate", &id, &["example.com"], &["app"], &k1, &[&k2, &k1])]).unwrap_err().contains("past key"));

    // Recovery: two root keys and the new key; one root key is not enough.
    assert!(log.append(&[pub_entry("recover", &id, &["example.com"], &["app"], &k3, &[&w.roots[0], &k3])]).unwrap_err().contains("root keys"));
    log.append(&[pub_entry("recover", &id, &["example.com"], &["app"], &k3, &[&w.roots[0], &w.roots[2], &k3])]).unwrap();

    // Scope change by the current key adds a domain.
    log.append(&[pub_entry("scope", &id, &["example.com", "example.net"], &["app"], &k3, &[&k3])]).unwrap();
    log.append(&[pub_release(&w, "net.example.notes", "1", &k3, &id)]).unwrap();

    // The current key yanks a release a past key signed.
    let mut y = yank_entry("com.example.weather", "1.0", "bad", &k3.sk, &k3.pk, NOW).unwrap();
    log.append(&[y.clone()]).unwrap();
    y.yank.as_mut().unwrap().signer = key_id(&k1.pk).unwrap();
    assert!(log.append(&[y]).is_err());

    log.sign_head(&w.cat.sk, NOW + 5, 14).unwrap();
    let l = c.update(&fetcher(cat.clone()), NOW + 5).unwrap();
    let p = &l.publishers[0];
    assert_eq!((p.recoveries, p.past.len(), p.key_id.clone()), (1, 2, key_id(&k3.pk).unwrap()));
    assert_eq!(l.latest("com.example.weather", "aarch64").unwrap().version, "1.1");
    assert!(l.latest("net.example.notes", "aarch64").is_some());
}

#[test]
fn third_party_catalogs_refuse() {
    let w = third_world("pubrefuse3");
    let log = Log::third_party(&w.dir.join("cat"));
    let (k1, k2) = (key(30), key(31));
    let id = publisher::publisher_id(&k1.pk).unwrap();
    let id2 = publisher::publisher_id(&k2.pk).unwrap();
    // Id must come from the key; signed by it; apps only; never org.atrium.
    assert!(log.append(&[pub_entry("register", &id2, &["example.com"], &["app"], &k1, &[&k1])]).unwrap_err().contains("derived"));
    assert!(log.append(&[pub_entry("register", &id, &["example.com"], &["app"], &k1, &[&k2])]).unwrap_err().contains("its key"));
    assert!(log.append(&[pub_entry("register", &id, &["example.com"], &["font"], &k1, &[&k1])]).unwrap_err().contains("only apps and scoped runtimes"));
    assert!(log.append(&[pub_entry("register", &id, &["atrium.org"], &["app"], &k1, &[&k1])]).unwrap_err().contains("org.atrium"));
    assert!(log.append(&[pub_entry("register", &id, &["Example.com"], &["app"], &k1, &[&k1])]).unwrap_err().contains("lowercase"));
    log.append(&[pub_entry("register", &id, &["example.com"], &["app"], &k1, &[&k1])]).unwrap();
    // Twice, or a second publisher claiming the same domain.
    assert!(log.append(&[pub_entry("register", &id, &["example.com"], &["app"], &k1, &[&k1])]).unwrap_err().contains("already"));
    assert!(log.append(&[pub_entry("register", &id2, &["example.com"], &["app"], &k2, &[&k2])]).unwrap_err().contains("belongs to"));

    // The same records in the Atrium catalog may carry other kinds.
    let w = world("pubfirst");
    let log = Log::open(&w.dir.join("cat"));
    log.append(&[pub_entry("register", &id, &["example.com"], &["app", "font"], &k1, &[&k1])]).unwrap();
}

#[test]
fn proofs() {
    let id = "pub:0123456789abcdef";
    assert!(publisher::proof_ok(&publisher::proof_text(id), id));
    assert!(publisher::proof_ok("v=spf1 -all\n\"atrium-publisher pub:0123456789abcdef\"", id));
    assert!(!publisher::proof_ok("atrium-publisher pub:0123456789abcdee", id));
    assert_eq!(publisher::prefix_of("shop.example.co.uk"), "uk.co.example.shop.");
}

/// A platform key stolen after entry 2: root.toml version 2 names a new
/// platform key and keeps the old one retired at 2. Machines already synced
/// and fresh machines end with the same catalog: the old key's first two
/// releases count, the thief's don't (and are listed as revoked), and the
/// new key publishes.
#[test]
fn retired_platform_key() {
    let w = world("retire");
    let cat = w.dir.join("cat");
    let log = Log::open(&cat);
    log.append(&[release(&w, "org.atrium.a", "1", &w.plat), release(&w, "org.atrium.b", "1", &w.plat)]).unwrap();
    // The thief, with the stolen platform key (and a way past CI).
    log.append(&[release(&w, "org.atrium.a", "2", &w.plat),
                 yank_entry("org.atrium.b", "1", "gone", &w.plat.sk, &w.plat.pk, NOW).unwrap()]).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let old_machine = client(&w);
    let l = old_machine.update(&fetcher(cat.clone()), NOW).unwrap();
    assert_eq!(l.latest("org.atrium.a", "aarch64").unwrap().version, "2");

    // Root version 2: new platform key, the stolen one retired at entry 2.
    let new_plat = key(6);
    let mut text = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &new_plat, 2);
    text += &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\nuntil = 2\n", w.plat.pk);
    let sigs = sign_root(&text, &w.roots[0].sk, &w.roots[0].pk).unwrap() + &sign_root(&text, &w.roots[2].sk, &w.roots[2].pk).unwrap();
    fs::write(cat.join(ROOT), &text).unwrap();
    fs::write(cat.join(ROOT_SIG), sigs).unwrap();
    // The publishing side refuses the retired key, takes the new one.
    assert!(log.append(&[release(&w, "org.atrium.c", "1", &w.plat)]).unwrap_err().contains("retired"));
    log.append(&[release(&w, "org.atrium.a", "3", &new_plat)]).unwrap();
    log.sign_head(&w.cat.sk, NOW + 10, 14).unwrap();

    let check = |l: &Local| {
        assert_eq!(l.size, 5);
        assert_eq!(l.latest("org.atrium.a", "aarch64").unwrap().version, "3");
        assert!(l.releases.iter().all(|r| !(r.id == "org.atrium.a" && r.version == "2")));
        assert!(l.is_revoked("org.atrium.a", "2") && !l.is_revoked("org.atrium.a", "1"));
        // The thief's yank didn't count.
        assert_eq!(l.latest("org.atrium.b", "aarch64").unwrap().version, "1");
    };
    check(&old_machine.update(&fetcher(cat.clone()), NOW + 10).unwrap());
    let w_fresh = World { dir: w.dir.join("fresh"), roots: vec![], cat: key(4), plat: key(5) };
    fs::create_dir_all(&w_fresh.dir).unwrap();
    let fresh = Client::init(&w_fresh.dir.join("state"), &text).unwrap();
    check(&fresh.update(&fetcher(cat.clone()), NOW + 10).unwrap());
    check(&log.replay().unwrap());

    // root.toml rules: only a platform key is retired, and not all of them.
    let bad = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &new_plat, 3).replace("kinds = [\"app\", \"layer\", \"font\"]\n", "kinds = [\"app\"]\nuntil = 0\n");
    assert!(Root::parse(&bad).unwrap_err().contains("every platform key"));
    let bad = text.replacen("roles = [\"catalog\"]\n", "roles = [\"catalog\"]\nuntil = 1\n", 1);
    assert!(Root::parse(&bad).unwrap_err().contains("only a platform key"));
}

#[test]
fn boot_role_is_strictly_scoped_and_unknown_roles_fail_closed() {
    let w = world("bootrole");
    let boot = key(40);
    let base = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &w.plat, 1);

    // Valid boot key parses and appears only via boot_keys / with_role("boot").
    let valid = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n", boot.pk);
    let root = Root::parse(&valid).unwrap();
    assert_eq!(root.boot_keys().count(), 1);
    assert_eq!(root.with_role("platform").count(), 1);
    assert_eq!(root.with_role("catalog").count(), 1);
    assert_eq!(root.with_role("root").count(), 3);

    // Unknown roles, empty roles, mixed boot roles, and package scopes on boot keys fail closed.
    let unknown = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"debugger\"]\n", boot.pk);
    assert!(Root::parse(&unknown).unwrap_err().contains("unknown role"));
    let empty_roles = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = []\n", boot.pk);
    assert!(Root::parse(&empty_roles).unwrap_err().contains("at least one role"));
    let mixed = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\", \"platform\"]\n", boot.pk);
    assert!(Root::parse(&mixed).unwrap_err().contains("no other role"));
    let scoped = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\nprefixes = [\"org.atrium.\"]\n", boot.pk);
    assert!(Root::parse(&scoped).unwrap_err().contains("package publishing scopes"));
    let retired = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\nuntil = 1\n", boot.pk);
    assert!(Root::parse(&retired).unwrap_err().contains("only a platform key"));

    // A boot key NEVER authorizes app bundles, catalog heads, root rotations, or yanks.
    fs::write(w.dir.join("cat").join(ROOT), &valid).unwrap();
    let log = Log::open(&w.dir.join("cat"));
    assert!(log.append(&[release(&w, "org.atrium.a", "1", &boot)]).unwrap_err().contains("not a publishing key"));
    assert!(log.sign_head(&boot.sk, NOW, 14).unwrap_err().contains("catalog key"));
    assert_eq!(root.count_signers(&valid, &sign_root(&valid, &boot.sk, &boot.pk).unwrap()), 0);
    // Even if a boot key signs a yank for a release, it is rejected.
    log.append(&[release(&w, "org.atrium.a", "1", &w.plat)]).unwrap();
    let y = yank_entry("org.atrium.a", "1", "bad", &boot.sk, &boot.pk, NOW).unwrap();
    assert!(log.append(&[y]).unwrap_err().contains("not signed by a publishing key"));
}

#[test]
fn boot_manifest_canonical_digest_verification_and_refusals() {
    use boot::{BootFile, BootManifest, SignedBootManifest};

    let w = world("bootmanifest");
    let boot_k = key(41);
    let base = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &w.plat, 1);
    let root_with_boot = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n", boot_k.pk);
    let root = Root::parse(&root_with_boot).unwrap();

    let kern_hash: Hash = [0x11u8; 32];
    let tess_hash: Hash = [0x22u8; 32];
    let manifest = BootManifest::new(
        "16.0-CURRENT-atrium-r1",
        vec![
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: tess_hash },
            BootFile { path: "/boot/kernel/kernel".into(), sha256: kern_hash },
        ],
        vec!["console".into(), "autoboot_delay".into()],
    )
    .unwrap();

    // Canonical text is sorted and round-trips strictly.
    let raw = manifest.canonical_text();
    assert_eq!(BootManifest::parse(&raw).unwrap(), manifest);
    assert!(raw.find("/boot/kernel/kernel").unwrap() < raw.find("/boot/kernel/tessera_fs.ko").unwrap());
    assert!(raw.find("allow-tunable autoboot_delay").unwrap() < raw.find("allow-tunable console").unwrap());

    // Expected PCR 9 matches SHA256(0^32 || SHA256(raw)).
    let d: [u8; 32] = Sha256::digest(raw.as_bytes()).into();
    assert_eq!(manifest.pcr9_digest(), d);
    let mut h = Sha256::new();
    h.update([0u8; 32]);
    h.update(d);
    let expected: [u8; 32] = h.finalize().into();
    assert_eq!(manifest.expected_pcr9(), expected);

    // Sign with boot key -> verifies; non-boot keys (platform, catalog, root) & missing sig fail closed.
    let signed = manifest.sign(&boot_k.sk, &boot_k.pk).unwrap();
    assert_eq!(
        SignedBootManifest::parse_and_verify(&signed.raw, &signed.sig_line(), &root).unwrap().manifest,
        manifest
    );
    assert!(SignedBootManifest::parse_and_verify(&signed.raw, "", &root).is_err());

    for non_boot in [&w.plat, &w.cat, &w.roots[0]] {
        let bad = manifest.sign(&non_boot.sk, &non_boot.pk).unwrap();
        assert!(SignedBootManifest::parse_and_verify(&bad.raw, &bad.sig_line(), &root)
            .unwrap_err()
            .contains("boot role"));
    }

    // Tampered manifest bytes fail closed.
    let tampered = signed.raw.replace("r1", "r2");
    assert!(SignedBootManifest::parse_and_verify(&tampered, &signed.sig_line(), &root).is_err());

    // File checks refuse unlisted modules and altered digests.
    assert!(manifest.check_file("/boot/kernel/kernel", &kern_hash).is_ok());
    assert!(manifest.check_file("/boot/kernel/kernel", &[0x99u8; 32]).is_err());
    assert!(manifest.check_file("/boot/kernel/evil.ko", &tess_hash).is_err());

    // Tunable allowlist allows listed safe tunables and refuses boot_single, kern.securelevel, and unlisted tunables.
    assert!(manifest.check_tunable("console", "efi").is_ok());
    assert!(manifest.check_tunable("boot_single", "YES").is_err());
    assert!(manifest.check_tunable("kern.securelevel", "-1").is_err());
    assert!(manifest.check_tunable("unlisted.sysctl", "1").is_err());

    // Manifest construction & parsing reject forbidden tunables directly.
    for bad_tunable in [
        "boot_single",
        "kern.securelevel",
        "evil_load",
        "init_path",
        "module_path",
        "loader_conf_files",
        "loader_conf_dirs",
        "local_loader_conf_files",
        "nextboot_enable",
        "nextboot_conf",
        "module_blacklist",
    ] {
        assert!(BootManifest::new(
            "16.0-CURRENT-atrium-r1",
            vec![BootFile { path: "/boot/kernel/kernel".into(), sha256: kern_hash }],
            vec![bad_tunable.into()],
        )
        .is_err());
        let forged = format!("atrium-boot-manifest/1\nrelease r1\nfile /boot/kernel/kernel {}\nallow-tunable {bad_tunable}\n", hex(&kern_hash));
        assert!(BootManifest::parse(&forged).is_err());
    }

    // Relative kernel/module paths are rejected (must be absolute /boot/...).
    assert!(BootManifest::new(
        "16.0-CURRENT-atrium-r1",
        vec![BootFile { path: "kernel".into(), sha256: kern_hash }],
        vec![],
    )
    .is_err());
}

/// Shared golden vectors cross-checked byte-for-byte with `arca/atrium-tpm/tests/unit_tests.rs`:
/// a `root-new --boot`-shaped `root.toml` including a `toml::to_string`-encoded retired platform key,
/// canonical manifest text, RFC 6979 signature line, `pcr9_digest`, and `expected_pcr9`.
#[test]
fn boot_golden_vectors_match_atrium_tpm() {
    use boot::{BootFile, BootManifest, SignedBootManifest};

    let (r1, r2, cat, plat_new, plat_old, boot_k) = (
        key(0x11), key(0x12), key(0x21), key(0x31), key(0x32), key(0x41),
    );

    #[derive(serde::Serialize)]
    struct RetiredKey { key: Vec<Key> }
    let retired_toml = toml::to_string(&RetiredKey {
        key: vec![Key {
            pem: plat_old.pk.clone(),
            roles: vec!["platform".into()],
            prefixes: vec!["org.atrium.".into()],
            kinds: vec!["app".into()],
            devices: false,
            until: Some(2),
        }],
    })
    .unwrap();

    let root_toml = format!(
        "schema = \"{ROOT_SCHEMA}\"\nname = \"Atrium\"\nversion = 2\nexpires = 2000000000\nthreshold = 1\n\
         \n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"layer\"]\ndevices = true\n\
         \n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n\
         \n{retired_toml}",
        r1.pk, r2.pk, cat.pk, plat_new.pk, boot_k.pk
    );
    let root = Root::parse(&root_toml).unwrap();
    assert_eq!(root.boot_keys().count(), 1);
    assert_eq!(key_id(&boot_k.pk).unwrap(), "1153e76a39728a27817efaaa441342d55ccc86296fe1a437b6437c1f0d1a4bdb");

    let m = BootManifest::new(
        "16.0-CURRENT-atrium-golden",
        vec![
            BootFile { path: "/boot/kernel/kernel".into(), sha256: [0xA1u8; 32] },
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: [0xB2u8; 32] },
        ],
        vec!["autoboot_delay".into(), "console".into()],
    )
    .unwrap();
    assert_eq!(
        m.canonical_text(),
        "atrium-boot-manifest/1\n\
         release 16.0-CURRENT-atrium-golden\n\
         file /boot/kernel/kernel a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1\n\
         file /boot/kernel/tessera_fs.ko b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2\n\
         allow-tunable autoboot_delay\n\
         allow-tunable console\n"
    );
    assert_eq!(
        hex(&m.pcr9_digest()),
        "6e5acc704ca95a0532aa7ad17cf4213ed7799729c0352f47c12d9ba1d101c2ce"
    );
    assert_eq!(
        hex(&m.expected_pcr9()),
        "107895f992cd9fc757f6c729f3da7ea8f2cbe99593060f4dfd9388d1ee1ccb6e"
    );
    let signed = m.sign(&boot_k.sk, &boot_k.pk).unwrap();
    assert_eq!(
        signed.sig_line(),
        "1153e76a39728a27817efaaa441342d55ccc86296fe1a437b6437c1f0d1a4bdb MEQCIANcsK9mLSPMV0yOpm9SqLOOqYE9PMbLNwXQ9QqkUzdkAiBj71FLpjS5QIQKkOlhgwwCzgFX66txBEPxWRnnU1Au+g==\n"
    );
    SignedBootManifest::parse_and_verify(&signed.raw, &signed.sig_line(), &root).unwrap();
}

#[test]
fn klp_merkle_log_append_sync_and_monotonic_epochs() {
    use boot::KlpCatalogEntry;

    let w = world("klp-sync");
    let boot_k = key(51);
    let base = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &w.plat, 1);
    let root_with_boot = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n", boot_k.pk);
    let sigs = sign_root(&root_with_boot, &w.roots[0].sk, &w.roots[0].pk).unwrap()
        + &sign_root(&root_with_boot, &w.roots[1].sk, &w.roots[1].pk).unwrap();
    let cat = w.dir.join("cat");
    fs::write(cat.join(ROOT), &root_with_boot).unwrap();
    fs::write(cat.join(ROOT_SIG), sigs).unwrap();

    let log = Log::open(&cat);
    let bid_sha1 = "ab".repeat(20);
    let bid_sha256 = "cd".repeat(32);

    let k1 = KlpCatalogEntry::sign_new(
        "org.atrium.klp.kern-1",
        "aarch64",
        "kernel",
        &bid_sha1,
        1,
        &[0x11u8; 32],
        2048,
        vec!["https://updates.atrium-os.example/klp-1.insula".into()],
        &boot_k.sk,
        &boot_k.pk,
    )
    .unwrap()
    .with_archive("22".repeat(32), 2560, format!("sha256:{}", "33".repeat(32)))
    .unwrap();

    let k2 = KlpCatalogEntry::sign_new(
        "org.atrium.klp.kern-1",
        "aarch64",
        "kernel",
        &bid_sha1,
        2,
        &[0x44u8; 32],
        4096,
        vec!["https://updates.atrium-os.example/klp-2.insula".into()],
        &boot_k.sk,
        &boot_k.pk,
    )
    .unwrap()
    .with_archive("55".repeat(32), 4608, format!("sha256:{}", "66".repeat(32)))
    .unwrap();

    let k_amd64 = KlpCatalogEntry::sign_new(
        "org.atrium.klp.tessera-1",
        "amd64",
        "tessera_fs.ko",
        &bid_sha256,
        1,
        &[0x77u8; 32],
        3072,
        vec!["https://updates.atrium-os.example/klp-amd64-1.insula".into()],
        &boot_k.sk,
        &boot_k.pk,
    )
    .unwrap()
    .with_archive("88".repeat(32), 3584, format!("sha256:{}", "99".repeat(32)))
    .unwrap();

    log.append(&[
        klp_entry(k1.clone(), NOW).unwrap(),
        klp_entry(k_amd64.clone(), NOW + 1).unwrap(),
    ])
    .unwrap();
    log.sign_head(&w.cat.sk, NOW + 2, 14).unwrap();

    let c = Client::init(&w.dir.join("state"), &root_with_boot).unwrap();
    let local = c.update(&fetcher(cat.clone()), NOW + 2).unwrap();
    assert_eq!(local.size, 2);
    assert_eq!(local.klps.len(), 2);
    assert_eq!(local.latest_klp("org.atrium.klp.kern-1", "aarch64").unwrap().patch_epoch, 1);
    assert_eq!(local.latest_klp("org.atrium.klp.tessera-1", "amd64").unwrap().patch_epoch, 1);

    // Non-monotonic / duplicate epoch on the same target/id/arch is refused.
    assert!(log.append(&[klp_entry(k1.clone(), NOW + 3).unwrap()]).unwrap_err().contains("published already"));
    let k_downgrade = KlpCatalogEntry::sign_new(
        "org.atrium.klp.kern-other",
        "aarch64",
        "kernel",
        &bid_sha1,
        1,
        &[0xaau8; 32],
        1024,
        vec!["https://updates.atrium-os.example/klp-old.insula".into()],
        &boot_k.sk,
        &boot_k.pk,
    )
    .unwrap();
    assert!(log.append(&[klp_entry(k_downgrade, NOW + 3).unwrap()]).unwrap_err().contains("non-monotonic"));

    // Advancing epoch succeeds and syncs incrementally.
    log.append(&[klp_entry(k2.clone(), NOW + 4).unwrap()]).unwrap();
    log.sign_head(&w.cat.sk, NOW + 5, 14).unwrap();
    let local = c.update(&fetcher(cat.clone()), NOW + 5).unwrap();
    assert_eq!(local.size, 3);
    assert_eq!(local.klps.len(), 3);
    assert_eq!(local.latest_klp("org.atrium.klp.kern-1", "aarch64").unwrap().patch_epoch, 2);
    assert_eq!(c.local().unwrap().klp_by_id("aarch64").len(), 1);
}

#[test]
fn klp_merkle_log_refuses_non_boot_keys_and_third_party() {
    use boot::KlpCatalogEntry;

    let w = world("klp-refuse");
    let boot_k = key(52);
    let pub_k = key(53);
    let base = root_text(&[&w.roots[0], &w.roots[1], &w.roots[2]], &w.cat, &w.plat, 1);
    let root_with_boot = format!("{base}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n", boot_k.pk);
    let cat = w.dir.join("cat");
    fs::write(cat.join(ROOT), &root_with_boot).unwrap();
    let log = Log::open(&cat);

    let pub_id = publisher::publisher_id(&pub_k.pk).unwrap();
    log.append(&[pub_entry("register", &pub_id, &["example.com"], &["app"], &pub_k, &[&pub_k])]).unwrap();

    let bid = "aa".repeat(20);
    // Platform, catalog, root, and publisher keys must all be refused for type = "klp".
    for (label, k, want) in [
        ("platform", &w.plat, "platform"),
        ("catalog", &w.cat, "boot role"),
        ("root", &w.roots[0], "boot role"),
        ("publisher", &pub_k, "publisher"),
    ] {
        let bad = KlpCatalogEntry::sign_new(
            "org.atrium.klp.bad",
            "aarch64",
            "kernel",
            &bid,
            1,
            &[0x11u8; 32],
            1024,
            vec!["https://updates.atrium-os.example/bad.insula".into()],
            &k.sk,
            &k.pk,
        )
        .unwrap();
        let err = log.append(&[klp_entry(bad, NOW).unwrap()]).unwrap_err();
        assert!(err.contains(want), "{label}: got {err}");
    }

    // type = "release" cannot smuggle kind = "klp".
    let mut smuggled = release(&w, "org.atrium.klp.smuggle", "1", &w.plat);
    smuggled.release.as_mut().unwrap().kind = "klp".into();
    assert!(log.append(&[smuggled]).unwrap_err().contains("type = \"klp\""));

    // Client::update also fails closed if a forged non-boot KLP entry is placed in a bundle
    // even with a validly signed catalog head!
    let plat_klp = KlpCatalogEntry::sign_new(
        "org.atrium.klp.forged",
        "aarch64",
        "kernel",
        &bid,
        1,
        &[0x11u8; 32],
        1024,
        vec!["https://updates.atrium-os.example/forged.insula".into()],
        &w.plat.sk,
        &w.plat.pk,
    )
    .unwrap();
    let mut entries = log.entries().unwrap();
    entries.push(klp_entry(plat_klp, NOW).unwrap().bytes());
    fs::write(cat.join(format!("entries/000000.p{}", entries.len())), encode_bundle(&entries)).unwrap();
    let _ = fs::remove_file(cat.join("entries/000000.p1"));
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let c = Client::init(&w.dir.join("state"), &root_with_boot).unwrap();
    assert!(c.update(&fetcher(cat.clone()), NOW).unwrap_err().contains("platform"));
    assert_eq!(c.local().unwrap().size, 0);

    // Third-party catalog strictly refuses type = "klp" even if a boot key is in its root.toml.
    let tw = third_world("klp-third");
    let tcat = tw.dir.join("cat");
    let troot = fs::read_to_string(tcat.join(ROOT)).unwrap();
    let troot_boot = format!("{troot}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n", boot_k.pk);
    let tsigs = sign_root(&troot_boot, &tw.roots[0].sk, &tw.roots[0].pk).unwrap()
        + &sign_root(&troot_boot, &tw.roots[1].sk, &tw.roots[1].pk).unwrap();
    fs::write(tcat.join(ROOT), &troot_boot).unwrap();
    fs::write(tcat.join(ROOT_SIG), tsigs).unwrap();
    let valid_klp = KlpCatalogEntry::sign_new(
        "org.atrium.klp.ok",
        "aarch64",
        "kernel",
        &bid,
        1,
        &[0x11u8; 32],
        1024,
        vec!["https://updates.example/ok.insula".into()],
        &boot_k.sk,
        &boot_k.pk,
    )
    .unwrap();
    let tlog = Log::third_party(&tcat);
    assert!(tlog.append(&[klp_entry(valid_klp.clone(), NOW).unwrap()]).unwrap_err().contains("third-party"));
    // And Client::third_party refuses on sync too.
    fs::create_dir_all(tcat.join(ENTRIES)).unwrap();
    fs::write(tcat.join("entries/000000.p1"), encode_bundle(&[klp_entry(valid_klp, NOW).unwrap().bytes()])).unwrap();
    Log::third_party(&tcat).sign_head(&tw.cat.sk, NOW, 14).unwrap();
    let tc = Client::third_party(&Client::init(&tw.dir.join("state"), &troot_boot).unwrap().dir);
    assert!(tc.update(&fetcher(tcat), NOW).unwrap_err().contains("third-party"));

    // Invalid arch and oversized archive fail validation.
    let bad_arch = KlpCatalogEntry::sign_new(
        "org.atrium.klp.arch",
        "riscv64",
        "kernel",
        &bid,
        1,
        &[0x11u8; 32],
        1024,
        vec!["https://updates.atrium-os.example/r.insula".into()],
        &boot_k.sk,
        &boot_k.pk,
    );
    assert!(bad_arch.unwrap_err().contains("aarch64 or amd64"));
}

#[test]
fn check_release_validates_optional_cas_fields() {
    let w = world("cas-release");
    let root = Log::open(&w.dir.join("cat")).root().unwrap();
    let scope = Scope {
        root: &root,
        publishers: &[],
        third_party: false,
    };

    let valid_entry = {
        let mut e = release(&w, "org.atrium.delta", "1.0.0", &w.plat);
        let r = e.release.as_mut().unwrap();
        r.cas_index_sha256 = "ab".repeat(32);
        r.cas_index_size = 512;
        r.cas_urls = vec!["https://cdn.example.org/cas".into()];
        e
    };
    let r = valid_entry.release.as_ref().unwrap();
    check_release(r, &scope).unwrap();

    // Partial/invalid CAS fields must fail closed.
    let mut bad_url = r.clone();
    bad_url.cas_urls = vec!["http://insecure.example.org/cas".into()];
    assert!(check_release(&bad_url, &scope).is_err());

    let mut bad_size = r.clone();
    bad_size.cas_index_size = 0;
    assert!(check_release(&bad_size, &scope).is_err());

    let mut oversized = r.clone();
    oversized.cas_index_size = crate::cas::MAX_CAS_INDEX_BYTES as u64 + 1;
    assert!(check_release(&oversized, &scope).is_err());

    let mut bad_hex = r.clone();
    bad_hex.cas_index_sha256 = "not-hex".into();
    assert!(check_release(&bad_hex, &scope).is_err());
}

#[test]
fn os_catalog_merkle_log_append_sync_and_refusals() {
    let w = world("os-cat");
    let boot_k = key(61);
    let cat_dir = w.dir.join("cat");
    let orig_root = fs::read_to_string(cat_dir.join(ROOT)).unwrap();
    let root_with_boot = format!(
        "{orig_root}\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n",
        boot_k.pk
    );
    let root_sig = sign_root(&root_with_boot, &w.roots[0].sk, &w.roots[0].pk).unwrap()
        + &sign_root(&root_with_boot, &w.roots[1].sk, &w.roots[1].pk).unwrap();
    fs::write(cat_dir.join(ROOT), &root_with_boot).unwrap();
    fs::write(cat_dir.join(ROOT_SIG), &root_sig).unwrap();

    let bm = boot::BootManifest::new(
        "16.0-atrium-v2",
        vec![
            boot::BootFile { path: "/boot/kernel/kernel".into(), sha256: [0x11u8; 32] },
            boot::BootFile { path: "/boot/kernel/rootfs.manifest".into(), sha256: [0x22u8; 32] },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = bm.sign(&boot_k.sk, &boot_k.pk).unwrap();
    let entry = boot::OsCatalogEntry {
        kind: boot::OS_KIND.into(),
        id: "org.atrium.os".into(),
        release: "16.0-atrium-v2".into(),
        arch: "aarch64".into(),
        boot_manifest: signed.raw.clone(),
        boot_manifest_sig: signed.sig_line(),
        bundle_archive_sha256: "ab".repeat(32),
        bundle_archive_size: 8192,
        bundle_urls: vec!["https://updates.atrium-os.example/os-v2.insula".into()],
        rootfs_cas_index_sha256: "cd".repeat(32),
        rootfs_cas_index_size: 2048,
        rootfs_cas_urls: vec!["https://updates.atrium-os.example/os-cas".into()],
        publisher: String::new(),
    };

    let log = Log::open(&cat_dir);
    assert_eq!(log.append(&[os_entry(entry.clone(), NOW).unwrap()]).unwrap(), 1);
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();

    let c = Client::init(&w.dir.join("state"), &root_with_boot).unwrap();
    let local = c.update(&fetcher(cat_dir.clone()), NOW).unwrap();
    assert_eq!(local.os_releases.len(), 1);
    assert_eq!(local.latest_os("aarch64").unwrap().release, "16.0-atrium-v2");
    assert!(local.latest_os("amd64").is_none());

    // Third-party catalog strictly refuses type = "os".
    let tw = third_world("os-third");
    let tcat = tw.dir.join("cat");
    let tlog = Log::third_party(&tcat);
    assert!(tlog
        .append(&[os_entry(entry, NOW).unwrap()])
        .unwrap_err()
        .contains("third-party"));
}

fn sample_source() -> SourceProvenance {
    SourceProvenance {
        url: "https://github.com/atrium-os/atrium.git".into(),
        commit: "a1".repeat(20),
        archive_sha256: String::new(),
        lock_sha256: "b2".repeat(32),
        toolchains: vec!["rust@1.91.0".into(), "c-dev@2026.11".into()],
        build_kind: "cargo".into(),
        subdir: "portcullis/opifex".into(),
        vendor_url: "https://releases.atrium-os.example/vendor/opifex-1.0.tar.gz".into(),
        vendor_sha256: "c3".repeat(32),
        source_date_epoch: NOW,
    }
}

#[test]
fn source_provenance_valid_canonical_digest_and_defaults() {
    let full = sample_source();
    full.validate().unwrap();

    let canonical = full.canonical_toml().unwrap();
    let reparsed = SourceProvenance::parse(&canonical).unwrap();
    assert_eq!(reparsed, full);
    assert_eq!(reparsed.canonical_toml().unwrap(), canonical);

    let digest = full.digest_hex().unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_eq!(digest, hex(&Sha256::digest(canonical.as_bytes())));

    // Any change alters the canonical digest.
    let mut mutated = full.clone();
    mutated.commit = "a2".repeat(20);
    assert_ne!(mutated.digest_hex().unwrap(), digest);

    // All allowlisted build kinds pass.
    for kind in ["cargo", "cmake", "meson"] {
        let mut s = full.clone();
        s.build_kind = kind.into();
        s.validate().unwrap();
    }

    // Minimal TOML omits optional fields and defaults build_kind = "cargo".
    let minimal_toml = format!(
        "url = \"https://github.com/atrium-os/atrium.git\"\n\
         commit = \"{}\"\n\
         lock_sha256 = \"{}\"\n\
         toolchains = [\"rust@1.91.0\"]\n",
        "12".repeat(20),
        "34".repeat(32),
    );
    let parsed_min = SourceProvenance::parse(&minimal_toml).unwrap();
    assert_eq!(parsed_min.build_kind, "cargo");
    assert!(parsed_min.archive_sha256.is_empty());
    assert!(parsed_min.subdir.is_empty());
    assert!(parsed_min.vendor_url.is_empty());
    assert!(parsed_min.vendor_sha256.is_empty());
    assert_eq!(parsed_min.source_date_epoch, 0);

    // Explicit default values produce the exact same canonical TOML and digest.
    let explicit_default_toml = format!(
        "{minimal_toml}archive_sha256 = \"\"\nbuild_kind = \"cargo\"\nsubdir = \"\"\nvendor_url = \"\"\nvendor_sha256 = \"\"\nsource_date_epoch = 0\n"
    );
    let parsed_explicit = SourceProvenance::parse(&explicit_default_toml).unwrap();
    assert_eq!(parsed_min, parsed_explicit);
    assert_eq!(
        parsed_min.canonical_toml().unwrap(),
        parsed_explicit.canonical_toml().unwrap()
    );
    assert_eq!(
        parsed_min.digest_hex().unwrap(),
        parsed_explicit.digest_hex().unwrap()
    );
    let canon_min = parsed_min.canonical_toml().unwrap();
    assert!(!canon_min.contains("archive_sha256"));
    assert!(!canon_min.contains("subdir"));
    assert!(!canon_min.contains("vendor_url"));
    assert!(!canon_min.contains("vendor_sha256"));
    assert!(!canon_min.contains("source_date_epoch"));

    // Boundary-valid URLs, lengths, toolchains, and timestamp.
    for ok_url in [
        "https://github.com:443/atrium-os/atrium.git",
        "https://127.0.0.1:8443/repo.git",
        "https://[::1]:8443/repo.git",
        "https://example.org/@team/app.git",
        "https://example.org/releases/v1.0..v2.0.tar.gz",
        "https://example.org/repo.git?ref=main",
    ] {
        let mut s = parsed_min.clone();
        s.url = ok_url.into();
        s.validate().unwrap();
    }
    let mut exact_bounds = parsed_min.clone();
    let prefix = "https://example.org/";
    exact_bounds.url = format!("{prefix}{}", "a".repeat(source::MAX_URL_LEN - prefix.len()));
    assert_eq!(exact_bounds.url.len(), source::MAX_URL_LEN);
    exact_bounds.subdir = "a".repeat(source::MAX_SUBDIR_LEN);
    exact_bounds.toolchains = (0..source::MAX_TOOLCHAINS)
        .map(|i| format!("tool{i}@1.{i}.0"))
        .collect();
    exact_bounds.source_date_epoch = source::MAX_SOURCE_DATE_EPOCH;
    exact_bounds.validate().unwrap();
    assert_eq!(
        SourceProvenance::parse(&exact_bounds.canonical_toml().unwrap()).unwrap(),
        exact_bounds
    );
}

#[test]
fn source_provenance_release_merkle_roundtrip_and_backward_compat() {
    let w = world("source-sync");
    let cat = w.dir.join("cat");
    let log = Log::open(&cat);

    // 1. Legacy release without `source` serializes without a [release.source] table and parses cleanly.
    let legacy = release(&w, "org.atrium.legacy", "1.0.0", &w.plat);
    let legacy_bytes = legacy.bytes();
    let legacy_text = std::str::from_utf8(&legacy_bytes).unwrap();
    assert!(!legacy_text.contains("[release.source]"));
    let legacy_parsed = Entry::parse(&legacy_bytes).unwrap();
    assert_eq!(legacy_parsed.release.as_ref().unwrap().source, None);

    // 2. Build a signed package folder on disk and create an entry with release_entry_with_source().
    let pkg = w.dir.join("pkg-src");
    fs::create_dir_all(&pkg).unwrap();
    let manifest = app_manifest("org.atrium.repro", "2.0.0");
    let sig = b64(&portcullis_sig::sign(manifest.as_bytes(), &w.plat.sk).unwrap());
    fs::write(pkg.join("atrium.toml"), &manifest).unwrap();
    fs::write(pkg.join("atrium.toml.sig"), &sig).unwrap();

    let src = sample_source();
    let with_src = release_entry_with_source(
        &pkg,
        "aarch64",
        &"cd".repeat(32),
        1024,
        vec!["https://example.org/org.atrium.repro-2.0.0.insula".into()],
        &w.plat.pk,
        NOW,
        src.clone(),
    )
    .unwrap();
    assert_eq!(with_src.release.as_ref().unwrap().source.as_ref(), Some(&src));

    // Existing release_entry() signature still works with source == None.
    let plain = release_entry(
        &pkg,
        "aarch64",
        &"cd".repeat(32),
        1024,
        vec!["https://example.org/org.atrium.repro-2.0.0.insula".into()],
        &w.plat.pk,
        NOW,
    )
    .unwrap();
    assert_eq!(plain.release.as_ref().unwrap().source, None);

    // Entry::with_source and Release::with_source reject invalid provenance and non-release entries.
    let mut bad_src = src.clone();
    bad_src.url = "http://insecure.example.org/repo.git".into();
    assert!(plain.clone().with_source(bad_src.clone()).unwrap_err().contains("https://"));
    assert!(plain.release.clone().unwrap().with_source(bad_src.clone()).unwrap_err().contains("https://"));
    assert!(release_entry_with_source(
        &pkg,
        "aarch64",
        &"cd".repeat(32),
        1024,
        vec!["https://example.org/org.atrium.repro-2.0.0.insula".into()],
        &w.plat.pk,
        NOW,
        bad_src,
    )
    .unwrap_err()
    .contains("https://"));
    let y = yank_entry("org.atrium.legacy", "1.0.0", "test", &w.plat.sk, &w.plat.pk, NOW).unwrap();
    assert!(y.with_source(src.clone()).unwrap_err().contains("release entry"));

    // 3. Append both legacy and provenance-bearing releases into the Merkle log and sync a Client.
    log.append(&[legacy, with_src]).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();

    let c = client(&w);
    let synced = c.update(&fetcher(cat.clone()), NOW).unwrap();
    assert_eq!(synced.size, 2);
    assert_eq!(synced.latest("org.atrium.legacy", "aarch64").unwrap().source, None);
    assert_eq!(
        synced.latest("org.atrium.repro", "aarch64").unwrap().source.as_ref(),
        Some(&src)
    );

    // Reloaded local catalog.toml and Log::replay() preserve exact provenance.
    let reloaded = c.local().unwrap();
    assert_eq!(reloaded, synced);
    let replayed = log.replay().unwrap();
    assert_eq!(
        replayed.latest("org.atrium.repro", "aarch64").unwrap().source.as_ref(),
        Some(&src)
    );

    // Local TOML serialization succeeds even when releases with [release.source], publishers, and revoked coexist.
    let mut full_local = synced.clone();
    full_local.revoked.push(("org.atrium.old".into(), "0.1".into(), "aarch64".into()));
    let encoded_local = toml::to_string(&full_local).unwrap();
    let decoded_local: Local = toml::from_str(&encoded_local).unwrap();
    assert_eq!(decoded_local, full_local);
}

#[test]
fn source_provenance_refuses_adversarial_urls() {
    let base = sample_source();
    let bad_urls: &[(&str, &str)] = &[
        ("", "must not be empty"),
        ("http://github.com/atrium-os/atrium.git", "https://"),
        ("file:///etc/passwd", "https://"),
        ("git://github.com/atrium-os/atrium.git", "https://"),
        ("ssh://git@github.com/atrium-os/atrium.git", "https://"),
        ("HTTPS://github.com/atrium-os/atrium.git", "https://"),
        ("--upload-pack=sh", "https://"),
        ("https://user:pass@github.com/atrium-os/atrium.git", "userinfo"),
        ("https://user@github.com/atrium-os/atrium.git", "userinfo"),
        ("https://github.com/atrium-os/my repo.git", "printable ASCII"),
        ("https://github.com/atrium-os/repo\t.git", "printable ASCII"),
        ("https://github.com/atrium-os/repo\n", "printable ASCII"),
        ("https://github.com/atrium-os/repo\0", "printable ASCII"),
        ("https://github.com/atrium-os/repo\x7f", "printable ASCII"),
        ("https://github.com/atrium-os/répô.git", "printable ASCII"),
        ("https://github.com/atrium-os\\repo.git", "backslash"),
        ("https://github.com/atrium-os/repo.git#frag", "fragment"),
        ("https://github.com/atrium-os/repo\"evil", "forbidden URI character"),
        ("https://github.com/atrium-os/repo|cmd", "forbidden URI character"),
        ("https://github.com/atrium-os/repo`id`", "forbidden URI character"),
        ("https://github.com/atrium-os/repo<x>", "forbidden URI character"),
        ("https://", "missing host"),
        ("https:///atrium-os/repo.git", "missing host"),
        ("https://?x=1", "missing host"),
        ("https://:443/atrium-os/repo.git", "host"),
        ("https://github.com:/repo.git", "port"),
        ("https://github.com:0/repo.git", "port"),
        ("https://github.com:70000/repo.git", "port"),
        ("https://github.com:abc/repo.git", "port"),
        ("https://-evil.example.org/repo.git", "host"),
        ("https://evil..example.org/repo.git", "host"),
        ("https://127.0.0.999/repo.git", "IPv4"),
        ("https://0177.0.0.1/repo.git", "IPv4"),
        ("https://[::1/repo.git", "IPv6"),
        ("https://[:::]/repo.git", "IPv6"),
        ("https://[::1]junk/repo.git", "IPv6"),
        ("https://github.com/atrium-os/../evil.git", "'.' or '..'"),
        ("https://github.com/..", "'.' or '..'"),
        ("https://github.com/atrium-os/./repo.git", "'.' or '..'"),
        ("https://github.com/atrium-os/%2e%2e/evil.git", "'.' or '..'"),
        ("https://github.com/atrium-os/.%2E/evil.git", "'.' or '..'"),
        ("https://github.com/atrium-os/%2e/repo.git", "'.' or '..'"),
        ("https://github.com/atrium-os/a%2fb", "path separator"),
        ("https://github.com/atrium-os/a%5cb", "path separator"),
        ("https://github.com/atrium-os/a%00b", "control character"),
        ("https://github.com/atrium-os/a%0ab", "control character"),
        ("https://github.com/atrium-os/a%2", "percent-encoding"),
        ("https://github.com/atrium-os/a%zz", "percent-encoding"),
        ("https://github.com/atrium-os/repo.git?x=%0d%0a", "control character"),
        ("https://github.com/atrium-os//repo.git", "'//'"),
    ];

    for (bad, expected) in bad_urls {
        let mut s = base.clone();
        s.url = (*bad).into();
        let err = s.validate().unwrap_err();
        assert!(err.contains(expected), "url {bad:?}: got {err:?}, expected {expected:?}");

        // vendor_url must enforce identical URL rules.
        let mut v = base.clone();
        v.vendor_url = (*bad).into();
        let verr = v.validate().unwrap_err();
        if bad.is_empty() {
            assert!(verr.contains("requires paired vendor_url"), "empty vendor_url: got {verr:?}");
        } else {
            assert!(verr.contains(expected), "vendor_url {bad:?}: got {verr:?}, expected {expected:?}");
        }
    }

    // Over 512 bytes.
    let mut long_url = base.clone();
    let prefix = "https://example.org/";
    long_url.url = format!("{prefix}{}", "a".repeat(source::MAX_URL_LEN - prefix.len() + 1));
    assert!(long_url.validate().unwrap_err().contains("maximum length"));
}

#[test]
fn source_provenance_refuses_adversarial_hashes_toolchains_subdir_and_fields() {
    let base = sample_source();

    // Commit hash checks: uppercase, 39 chars, 41 chars, non-hex.
    for bad_commit in [
        "A1".repeat(20),
        "a".repeat(39),
        "a".repeat(41),
        format!("{}g", "a".repeat(39)),
        String::new(),
    ] {
        let mut s = base.clone();
        s.commit = bad_commit.clone();
        let err = s.validate().unwrap_err();
        assert!(err.contains("40 lowercase hex"), "commit {bad_commit:?}: {err}");
    }

    // lock_sha256 checks: uppercase, 63 chars, 65 chars, sha256: prefix.
    for bad_lock in [
        "B2".repeat(32),
        "b".repeat(63),
        "b".repeat(65),
        format!("sha256:{}", "b".repeat(64)),
        String::new(),
    ] {
        let mut s = base.clone();
        s.lock_sha256 = bad_lock.clone();
        let err = s.validate().unwrap_err();
        assert!(err.contains("64 lowercase hex"), "lock {bad_lock:?}: {err}");
    }

    // Toolchains: empty, >8, exact duplicate, duplicate layer name, invalid token syntax.
    let mut empty_tc = base.clone();
    empty_tc.toolchains = vec![];
    assert!(empty_tc.validate().unwrap_err().contains("at least one"));

    let mut too_many_tc = base.clone();
    too_many_tc.toolchains = (0..=source::MAX_TOOLCHAINS)
        .map(|i| format!("tool{i}@1.0"))
        .collect();
    assert!(too_many_tc.validate().unwrap_err().contains("at most 8"));

    let mut dup_tc = base.clone();
    dup_tc.toolchains = vec!["rust@1.91.0".into(), "rust@1.91.0".into()];
    assert!(dup_tc.validate().unwrap_err().contains("duplicate"));

    let mut dup_name_tc = base.clone();
    dup_name_tc.toolchains = vec!["rust@1.91.0".into(), "rust@1.92.0".into()];
    assert!(dup_name_tc.validate().unwrap_err().contains("duplicate"));

    for bad_tc in [
        "rust",
        "@1.0",
        "rust@",
        "Rust@1.0",
        "-rust@1.0",
        "rust@-1.0",
        "../rust@1.0",
        "rust@../1.0",
        "rust@1/2",
        "rust@1 0",
        "rust@1.0@2.0",
    ] {
        let mut s = base.clone();
        s.toolchains = vec![bad_tc.into()];
        let err = s.validate().unwrap_err();
        assert!(err.contains("invalid layer reference"), "tc {bad_tc:?}: {err}");
    }

    let mut huge_tc = base.clone();
    huge_tc.toolchains = vec![format!("rust@{}", "1".repeat(source::MAX_TOOLCHAIN_LEN))];
    assert!(huge_tc.validate().unwrap_err().contains("entry length"));

    // build_kind allowlist.
    for bad_kind in ["", "make", "CARGO", "sh", "bazel"] {
        let mut s = base.clone();
        s.build_kind = bad_kind.into();
        assert!(s.validate().unwrap_err().contains("not allowed"), "kind {bad_kind:?}");
    }

    // subdir traversal & injection checks.
    for (bad_sub, expected) in [
        ("/abs/path", "relative"),
        ("..", "'.', '..'"),
        ("../escape", "'.', '..'"),
        ("a/../b", "'.', '..'"),
        ("a/..", "'.', '..'"),
        (".", "'.', '..'"),
        ("./a", "'.', '..'"),
        ("a/./b", "'.', '..'"),
        ("a//b", "'//'"),
        ("a/b/", "end with '/'"),
        ("a\\b", "backslash"),
        ("a\0b", "control"),
        ("a\nb", "control"),
        ("a b", "safe ASCII"),
        ("a;rm", "safe ASCII"),
        ("C:foo", "safe ASCII"),
        ("--flag", "start with '-'"),
    ] {
        let mut s = base.clone();
        s.subdir = bad_sub.into();
        let err = s.validate().unwrap_err();
        assert!(err.contains(expected), "subdir {bad_sub:?}: got {err:?}, expected {expected:?}");
    }
    let mut long_sub = base.clone();
    long_sub.subdir = "a".repeat(source::MAX_SUBDIR_LEN + 1);
    assert!(long_sub.validate().unwrap_err().contains("maximum length"));

    // vendor_url and vendor_sha256 must be paired.
    let mut url_only = base.clone();
    url_only.vendor_sha256.clear();
    assert!(url_only.validate().unwrap_err().contains("requires paired vendor_sha256"));

    let mut sha_only = base.clone();
    sha_only.vendor_url.clear();
    assert!(sha_only.validate().unwrap_err().contains("requires paired vendor_url"));

    let mut bad_vendor_sha = base.clone();
    bad_vendor_sha.vendor_sha256 = "C3".repeat(32);
    assert!(bad_vendor_sha.validate().unwrap_err().contains("64 lowercase hex"));

    // source_date_epoch upper bound & negative TOML value.
    let mut future = base.clone();
    future.source_date_epoch = source::MAX_SOURCE_DATE_EPOCH + 1;
    assert!(future.validate().unwrap_err().contains("exceeds maximum allowed timestamp"));

    let mut max_u64 = base.clone();
    max_u64.source_date_epoch = u64::MAX;
    assert!(max_u64.validate().unwrap_err().contains("exceeds maximum allowed timestamp"));
    assert!(max_u64.canonical_toml().unwrap_err().contains("exceeds maximum allowed timestamp"));

    let neg_epoch_toml = format!(
        "url = \"https://github.com/atrium-os/atrium.git\"\n\
         commit = \"{}\"\n\
         lock_sha256 = \"{}\"\n\
         toolchains = [\"rust@1.91.0\"]\n\
         source_date_epoch = -1\n",
        "12".repeat(20),
        "34".repeat(32),
    );
    assert!(SourceProvenance::parse(&neg_epoch_toml).is_err());

    // Unknown TOML field refused by #[serde(deny_unknown_fields)].
    let unknown_field_toml = format!(
        "url = \"https://github.com/atrium-os/atrium.git\"\n\
         commit = \"{}\"\n\
         lock_sha256 = \"{}\"\n\
         toolchains = [\"rust@1.91.0\"]\n\
         extra_injection = \"evil\"\n",
        "12".repeat(20),
        "34".repeat(32),
    );
    assert!(SourceProvenance::parse(&unknown_field_toml).unwrap_err().contains("unknown field"));

    // Oversized standalone TOML rejected before parsing.
    let oversized = " ".repeat(source::MAX_PROVENANCE_TOML_BYTES + 1);
    assert!(SourceProvenance::parse(&oversized).unwrap_err().contains("exceeds maximum size"));
}

#[test]
fn source_provenance_fails_closed_in_entry_parse_log_append_and_client_update() {
    let w = world("source-failclosed");
    let cat = w.dir.join("cat");
    let log = Log::open(&cat);
    let root = log.root().unwrap();
    let scope = Scope {
        root: &root,
        publishers: &[],
        third_party: false,
    };

    // 1. check_release and Log::append refuse an in-memory Release with malformed source.
    let mut bad_entry = release(&w, "org.atrium.badsrc", "1.0.0", &w.plat);
    let mut bad_src = sample_source();
    bad_src.vendor_sha256.clear();
    bad_entry.release.as_mut().unwrap().source = Some(bad_src);
    assert!(
        check_release(bad_entry.release.as_ref().unwrap(), &scope)
            .unwrap_err()
            .contains("requires paired vendor_sha256")
    );
    assert!(
        log.append(&[bad_entry.clone()])
            .unwrap_err()
            .contains("requires paired vendor_sha256")
    );
    assert!(log.entries().unwrap().is_empty());

    // 2. Entry::parse rejects raw TOML with malformed [release.source] or unknown fields.
    let bad_bytes = bad_entry.bytes();
    assert!(Entry::parse(&bad_bytes).unwrap_err().contains("requires paired vendor_sha256"));

    let valid_entry = release(&w, "org.atrium.good", "1.0.0", &w.plat)
        .with_source(sample_source())
        .unwrap();
    let valid_toml = String::from_utf8(valid_entry.bytes()).unwrap();
    let with_unknown_field = format!("{valid_toml}sneaky = true\n");
    assert!(Entry::parse(with_unknown_field.as_bytes()).unwrap_err().contains("unknown field"));

    // 3. Client::update fails closed if a catalog bundle carries a malformed [release.source],
    //    even when signed by the catalog key!
    fs::create_dir_all(cat.join(ENTRIES)).unwrap();
    fs::write(cat.join("entries/000000.p1"), encode_bundle(&[bad_bytes])).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let c = client(&w);
    assert!(
        c.update(&fetcher(cat.clone()), NOW)
            .unwrap_err()
            .contains("requires paired vendor_sha256")
    );
    assert_eq!(c.local().unwrap().size, 0);

    // 4. Client::local fails closed if cached catalog.toml is tampered to contain invalid source.
    fs::remove_file(cat.join("entries/000000.p1")).unwrap();
    log.append(&[valid_entry]).unwrap();
    log.sign_head(&w.cat.sk, NOW, 14).unwrap();
    let synced = c.update(&fetcher(cat), NOW).unwrap();
    assert_eq!(synced.size, 1);

    let local_path = c.dir.join(LOCAL);
    let local_text = fs::read_to_string(&local_path).unwrap();
    let tampered_local = local_text.replace("https://github.com/", "http://github.com/");
    assert_ne!(tampered_local, local_text);
    fs::write(&local_path, tampered_local).unwrap();
    assert!(c.local().unwrap_err().contains("https://"));
}

#[test]
fn source_provenance_optional_archive_sha256_roundtrip_and_refusals() {
    let mut base = sample_source();
    assert!(base.archive_sha256.is_empty());
    let canon_without = base.canonical_toml().unwrap();
    assert!(!canon_without.contains("archive_sha256"));

    // Valid 64 lowercase hex round-trips cleanly and alters canonical TOML + digest.
    let mut with_arch = base.clone();
    with_arch.archive_sha256 = "d4".repeat(32);
    with_arch.validate().unwrap();
    let canon_with = with_arch.canonical_toml().unwrap();
    assert!(canon_with.contains(&format!("archive_sha256 = \"{}\"", "d4".repeat(32))));
    assert_eq!(SourceProvenance::parse(&canon_with).unwrap(), with_arch);
    assert_ne!(with_arch.digest_hex().unwrap(), base.digest_hex().unwrap());

    // Malformed, uppercase, short, long, and non-hex archive_sha256 values fail closed.
    for bad in [
        "D4".repeat(32),
        "d4".repeat(31),
        format!("{}a", "d4".repeat(32)),
        format!("{}g", "d".repeat(63)),
        "not-hex".to_string(),
        format!("sha256:{}", "d4".repeat(32)),
    ] {
        base.archive_sha256 = bad.clone();
        let err = base.validate().unwrap_err();
        assert!(
            err.contains("source.archive_sha256"),
            "expected archive_sha256 error for {bad:?}, got {err}"
        );
        let raw_toml = format!(
            "url = \"https://github.com/atrium-os/atrium.git\"\n\
             commit = \"{}\"\n\
             archive_sha256 = \"{bad}\"\n\
             lock_sha256 = \"{}\"\n\
             toolchains = [\"rust@1.91.0\"]\n",
            "12".repeat(20),
            "34".repeat(32),
        );
        assert!(
            SourceProvenance::parse(&raw_toml)
                .unwrap_err()
                .contains("source.archive_sha256"),
            "expected parse refusal for archive_sha256={bad:?}"
        );
    }
}
