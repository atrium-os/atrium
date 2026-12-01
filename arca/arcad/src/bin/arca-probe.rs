//! `arca-probe` — a test client for arcad, for the VM gates. Run it as
//! different uids (`su -m <user> -c ...`) to see what each identity gets.
//!
//! ```text
//! arca-probe SOCK unlock USER PASSCODE      # as Vestibulum's uid
//! arca-probe SOCK lock USER
//! arca-probe SOCK state USER
//! arca-probe SOCK store VALUE               # prints the new item id (hex)
//! arca-probe SOCK release ID
//! arca-probe SOCK list
//! arca-probe SOCK mint ACCOUNT              # ed25519; prints id and pubkey
//! arca-probe SOCK sign ID MESSAGE
//! arca-probe SOCK store-for HOST[:PORT] VALUE  # an API token for https://HOST[:PORT]
//! arca-probe SOCK list-for HOST
//! arca-probe - persona PUBHEX APP            # the app's courier persona
//! arca-probe SOCK accounts USER PUBHEX APP # as arca-ui's uid: the chip's list
//! arca-probe SOCK generate USER PUBHEX APP # as arca-ui's uid: a handle
//! arca-probe SOCK hold USER PUBHEX APP VALUE [vpn]  # as arca-ui's uid: a typed value's handle
//! arca-probe SOCK share-save HANDLE HOST PORT PATH KEYHEX ACCOUNT  # as the file manager
//! arca-probe SOCK share-mint HOST PORT PATH KEYHEX ACCOUNT         # as the file manager
//! arca-probe SOCK share-list                                       # as the file manager
//! arca-probe SOCK share-items KEYHEX          # as a share server's uid
//! arca-probe SOCK share-fill KEYHEX ID        # as a share server's uid
//! arca-probe SOCK vk-mint USER PERSONA UUIDHEX LABEL       # as a volume service
//! arca-probe SOCK vk-load USER PERSONA KEYID UUIDHEX GROUP # as a volume service
//! arca-probe SOCK vk-record USER PERSONA KEYID             # as a volume service
//! arca-probe SOCK vk-forget USER PERSONA KEYID             # as a volume service
//! arca-probe SOCK vk-sweep USER PERSONA KEYID UUIDHEX      # every op: the longest reply
//! arca-probe SOCK vk-find USER KEYID UUIDHEX               # as a volume service: whose stick
//! arca-probe SOCK web-ticket HOST[:PORT] PARTITION METHOD PATH REASON INITIATOR  # as the web broker
//! arca-probe SOCK web-set-cookie TICKET METHOD PATH NAME VALUE ATTRS  # as a web courier: redeem, then Set-Cookie
//! ```
//!
//! Prints `status=N` and any body; exits 0 whatever the status, so a
//! script can compare. Never use it on a real user's store: `release`
//! prints the value.

use std::os::unix::net::UnixStream;
use std::process::ExitCode;

use arca_store::codec::Writer;
use arcad::client::VestibulumLink;
use arcad::proto::{self, broker_op, op, share_op, sigillum_op, volume_op};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()).collect()
}

fn call(sock: &str, opc: u16, body: &[u8]) -> (u8, Vec<u8>) {
    let mut s = UnixStream::connect(sock).expect("connect");
    proto::write_request(&mut s, opc, body).expect("write");
    let (st, b) = proto::read_reply(&mut s).expect("read");
    (st, b.as_ref().to_vec())
}

fn main() -> ExitCode {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        eprintln!("usage: arca-probe SOCK CMD ...");
        return ExitCode::from(2);
    }
    let sock = &a[1];
    let arg = |i: usize| a.get(i).map(String::as_str).unwrap_or("");
    let mut w = Writer::new();
    if arg(2) == "persona" {
        let p: [u8; 32] = unhex(arg(3)).try_into().unwrap_or([0; 32]);
        println!("{}", arcad::courier::app_persona(&p, arg(4)));
        return ExitCode::SUCCESS;
    }
    let (st, body) = match arg(2) {
        "store-for" => {
            w.u16(4);
            w.u8(2);
            w.str("probe-token");
            let (h, port) = host_port(arg(3));
            arcad::proto::write_endpoint(&mut w, h, port);
            w.bytes(arg(4).as_bytes());
            call(sock, op::STORE_FOR, &w.buf)
        }
        "list-for" => {
            let (h, port) = host_port(arg(3));
            arcad::proto::write_endpoint(&mut w, h, port);
            call(sock, op::LIST_FOR, &w.buf)
        }
        "unlock" => {
            match VestibulumLink::new(sock).unlock(arg(3), arg(4).as_bytes()) {
                Ok(u) => println!("unlocked {u:?}"),
                Err(e) => println!("error {e:?}"),
            }
            return ExitCode::SUCCESS;
        }
        "unlock-tpm" => {
            let rec: [u8; 32] = unhex(arg(5)).try_into().unwrap_or_else(|_| panic!("need 32-byte recovery hex"));
            match VestibulumLink::new(sock).unlock_or_create_with_recovery(arg(3), arg(4).as_bytes(), &rec) {
                Ok(u) => println!("unlocked {u:?}"),
                Err(e) => println!("error {e:?}"),
            }
            return ExitCode::SUCCESS;
        }
        "create-tpm" => {
            let rec: [u8; 32] = unhex(arg(5)).try_into().unwrap_or_else(|_| panic!("need 32-byte recovery hex"));
            match VestibulumLink::new(sock).create_with_recovery(arg(3), arg(4).as_bytes(), &rec) {
                Ok(()) => println!("created"),
                Err(e) => println!("error {e:?}"),
            }
            return ExitCode::SUCCESS;
        }
        "rewrap" => {
            match VestibulumLink::new(sock).rewrap(arg(3), arg(4).as_bytes(), arg(5).as_bytes()) {
                Ok(()) => println!("rewrapped"),
                Err(e) => println!("error {e:?}"),
            }
            return ExitCode::SUCCESS;
        }
        "recover" => {
            let rec: [u8; 32] = unhex(arg(4)).try_into().unwrap_or_else(|_| panic!("need 32-byte recovery hex"));
            match VestibulumLink::new(sock).recover(arg(3), &rec, arg(5).as_bytes()) {
                Ok(()) => println!("recovered"),
                Err(e) => println!("error {e:?}"),
            }
            return ExitCode::SUCCESS;
        }
        "rotate-persona" => {
            match VestibulumLink::new(sock).rotate_persona(arg(3), arg(4)) {
                Ok(()) => println!("rotated"),
                Err(e) => println!("error {e:?}"),
            }
            return ExitCode::SUCCESS;
        }
        "lock" => {
            w.str(arg(3));
            call(sock, op::V_LOCK, &w.buf)
        }
        "state" => {
            w.str(arg(3));
            call(sock, op::V_STATE, &w.buf)
        }
        "store" => {
            w.u16(1);
            w.u8(2);
            w.str("probe");
            w.bytes(arg(3).as_bytes());
            call(sock, op::STORE, &w.buf)
        }
        // A system service's bond key in the machine store (§6.4).
        "store-bond" => {
            w.u16(7);
            w.u8(1);
            w.str("probe-bond");
            w.bytes(arg(3).as_bytes());
            call(sock, op::STORE, &w.buf)
        }
        "release" => call(sock, op::RELEASE, &unhex(arg(3))),
        "delete" => call(sock, op::DELETE, &unhex(arg(3))),
        "list" => call(sock, op::LIST, &[]),
        // The Navigator's broker asking for a request's ticket (arca.md §8.2).
        "web-ticket" => {
            let (h, port) = host_port(arg(3));
            arcad::proto::write_endpoint(&mut w, h, port);
            w.str(arg(4));
            w.u8(arg(5).parse().unwrap_or(0));
            w.str(arg(6));
            w.u8(arg(7).parse().unwrap_or(0));
            w.str(arg(8));
            w.u8(1);
            w.str("");
            call(sock, proto::broker_op::W_TICKET, &w.buf)
        }
        // A web courier, as arcad sees one: the request's cookies (which
        // redeems the ticket), then a Set-Cookie of its response.
        "web-set-cookie" => {
            let t = unhex(arg(3));
            w.str(arg(5));
            w.raw(&t);
            w.u8(arg(4).parse().unwrap_or(0));
            w.str("");
            let (st, _) = call(sock, proto::courier_op::COOKIES, &w.buf);
            if st != 0 {
                println!("status={st} (cookies)");
                return ExitCode::SUCCESS;
            }
            let mut w = Writer::new();
            w.str(arg(6));
            w.bytes(arg(7).as_bytes());
            w.bytes(arg(8).as_bytes());
            w.str(arg(5));
            w.raw(&t);
            call(sock, proto::courier_op::SET_COOKIE, &w.buf)
        }
        "mint" => {
            w.u16(0x100);
            w.u8(2);
            w.str(arg(3));
            call(sock, op::MINT, &w.buf)
        }
        // A verify-each-use key: each SIGN is asked of Sigillum first.
        "mint-veu" => {
            w.u16(0x100);
            w.u8(3);
            w.str(arg(3));
            call(sock, op::MINT, &w.buf)
        }
        "sign" => {
            w.raw(&unhex(arg(3)));
            w.bytes(arg(4).as_bytes());
            call(sock, op::SIGN, &w.buf)
        }
        "accounts" | "generate" => {
            w.str(arg(3));
            w.raw(&unhex(arg(4)));
            w.str(arg(5));
            call(sock, if arg(2) == "accounts" { op::U_ACCOUNTS } else { op::U_GENERATE }, &w.buf)
        }
        "hold" => {
            w.str(arg(3));
            w.raw(&unhex(arg(4)));
            w.str(arg(5));
            w.bytes(arg(6).as_bytes());
            // `vpn`: for Crypta's engines only (TAKE_VPN).
            if arg(7) == "vpn" {
                w.u8(op::HOLD_FOR_VPN);
            }
            call(sock, op::U_HOLD, &w.buf)
        }
        "share-save" | "share-mint" => {
            let save = arg(2) == "share-save";
            let at = if save { 4 } else { 3 };
            if save {
                w.raw(&unhex(arg(3)));
            }
            let key: [u8; 32] = unhex(arg(at + 3)).try_into().unwrap_or([0; 32]);
            // ARCA_PROBE_PROTO=webdav or smb for a WebDAV or SMB share.
            let proto = std::env::var("ARCA_PROBE_PROTO").ok().and_then(|p| arca_store::ShareProto::from_name(&p)).unwrap_or(arca_store::ShareProto::Sftp);
            let Ok(share) = arca_store::Recipient::share(proto, arg(at), arg(at + 1).parse().unwrap_or(0), arg(at + 2), key) else {
                eprintln!("bad share");
                return ExitCode::from(2);
            };
            arcad::share::write_share(&mut w, &share);
            w.str(arg(at + 4));
            call(sock, if save { share_op::SH_SAVE } else { share_op::SH_MINT }, &w.buf)
        }
        "share-list" => call(sock, share_op::SH_LIST, &[]),
        "share-items" => call(sock, share_op::SH_ITEMS, &unhex(arg(3))),
        "share-fill" => {
            w.raw(&unhex(arg(3)));
            w.raw(&unhex(arg(4)));
            call(sock, share_op::SH_FILL, &w.buf)
        }
        // Tessera volume keys (tessera-encryption.md §4.3): the caller names
        // the owner; arcad never returns the key.
        "vk-mint" => {
            w.str(arg(3));
            w.str(arg(4));
            w.raw(&unhex(arg(5)));
            w.u64(0);
            w.str(arg(6));
            call(sock, volume_op::VK_MINT, &w.buf)
        }
        "vk-load" => {
            w.str(arg(3));
            w.str(arg(4));
            w.raw(&unhex(arg(5)));
            w.raw(&unhex(arg(6)));
            w.u64(arg(7).parse().unwrap_or(0));
            call(sock, volume_op::VK_LOAD, &w.buf)
        }
        "vk-find" => {
            w.str(arg(3));
            w.raw(&unhex(arg(4)));
            w.raw(&unhex(arg(5)));
            w.u64(0);
            call(sock, volume_op::VK_FIND, &w.buf)
        }
        "vk-record" | "vk-forget" => {
            w.str(arg(3));
            w.str(arg(4));
            w.raw(&unhex(arg(5)));
            call(sock, if arg(2) == "vk-record" { volume_op::VK_RECORD } else { volume_op::VK_FORGET }, &w.buf)
        }
        "persona-destroy" | "persona-rotate" => {
            w.str(arg(3));
            w.str(arg(4));
            call(sock, if arg(2) == "persona-destroy" { volume_op::PERSONA_DESTROY } else { volume_op::PERSONA_ROTATE }, &w.buf)
        }
        "passkey-create-hw" => {
            w.str(arg(3));
            w.str(arg(4));
            w.bytes(&unhex(arg(5)));
            w.str(arg(6));
            w.str(arg(7));
            w.u8(1); // user verified
            w.u8(1); // device_bound
            call(sock, sigillum_op::P_CREATE, &w.buf)
        }
        "passkey-assert" => {
            w.str(arg(3));
            w.str(arg(4));
            w.raw(&unhex(arg(5))); // 16-byte credential id
            w.u8(1);               // user verified
            w.raw(&unhex(arg(6))); // 32-byte client_data_hash
            call(sock, sigillum_op::P_ASSERT, &w.buf)
        }
        "passkey-list" => {
            w.str(arg(3));
            w.str(arg(4));
            call(sock, sigillum_op::P_LIST, &w.buf)
        }
        "dbsc-create" => {
            let (h, port) = host_port(arg(3));
            proto::write_endpoint(&mut w, h, port);
            w.str(arg(4));
            w.str(arg(5));
            call(sock, broker_op::W_DBSC_CREATE, &w.buf)
        }
        "dbsc-sign" => {
            let (h, port) = host_port(arg(3));
            proto::write_endpoint(&mut w, h, port);
            w.str(arg(4));
            w.raw(&unhex(arg(5)));
            w.bytes(&unhex(arg(6)));
            call(sock, broker_op::W_DBSC_SIGN, &w.buf)
        }
        "dbsc-pubkey" | "dbsc-delete" => {
            let (h, port) = host_port(arg(3));
            proto::write_endpoint(&mut w, h, port);
            w.str(arg(4));
            w.raw(&unhex(arg(5)));
            call(sock, if arg(2) == "dbsc-pubkey" { broker_op::W_DBSC_PUBKEY } else { broker_op::W_DBSC_DELETE }, &w.buf)
        }
        // Every op but VK_FORGET and VK_MINT (whose reply is a key id) with
        // each body shape that names the key: prints the longest reply body
        // (a volume key is 32 bytes).
        "vk-sweep" => {
            let (kid, uuid) = (unhex(arg(5)), unhex(arg(6)));
            let mut owner = Writer::new();
            owner.str(arg(3));
            owner.str(arg(4));
            owner.raw(&kid);
            let mut scoped = Writer::new();
            scoped.buf = owner.buf.clone();
            scoped.raw(&uuid);
            scoped.u64(0);
            let (mut longest, mut at) = (0usize, 0u16);
            for o in 0u16..=0xff {
                if o == volume_op::VK_FORGET || o == volume_op::VK_MINT {
                    continue;
                }
                for b in [kid.clone(), owner.buf.clone(), scoped.buf.clone(), Vec::new()] {
                    let Ok(mut s) = UnixStream::connect(sock) else { continue };
                    if proto::write_request(&mut s, o, &b).is_err() {
                        continue;
                    }
                    if let Ok((_, r)) = proto::read_reply(&mut s) {
                        if r.as_ref().len() > longest {
                            (longest, at) = (r.as_ref().len(), o);
                        }
                    }
                }
            }
            println!("longest={longest} op={at:#x}");
            return ExitCode::SUCCESS;
        }
        "pcr-extend" => {
            use atrium_tpm::wire::{build_command, parse_response, AuthCmd, Writer as WireWriter, TPM_ALG_SHA256};
            use atrium_tpm::TpmTransport;
            let tpm_spec = arg(3);
            let pcr: u32 = arg(4).parse().expect("pcr index");
            let digest: [u8; 32] = unhex(arg(5)).try_into().expect("32-byte digest hex");
            let cfg = if tpm_spec.starts_with("unix:") || tpm_spec.starts_with("tcp:") {
                arcad::tpm::TpmConfig::Swtpm(tpm_spec.into())
            } else {
                arcad::tpm::TpmConfig::Device(tpm_spec.into())
            };
            let mut client = arcad::tpm::connect_transport(&cfg)
                .expect("connect transport")
                .expect("tpm present");
            let mut w = WireWriter::new();
            w.u32(1).unwrap();
            w.u16(TPM_ALG_SHA256).unwrap();
            w.raw(&digest).unwrap();
            let cmd = build_command(0x0000_0182, &[pcr], &[AuthCmd::password(&[])], w.as_slice()).unwrap();
            let raw = client.transport_mut().transmit(&cmd).expect("PCR_Extend transmit");
            parse_response(&raw, 0).expect("PCR_Extend response");
            println!("extended pcr={pcr}");
            return ExitCode::SUCCESS;
        }
        // TEST-ONLY helper for VM gates: uses hardcoded deterministic test keys (`[0x11..0x44; 32]`).
        // Never use these keys or generated `root.toml` in production.
        "boot-p5-prepare" => {
            use atrium_tpm::boot::{
                hex_encode, pcr_selection, verifying_key_id_hex, verifying_key_to_pem, BootFile,
                BootManifest, BootPolicy, b64_encode, DEFAULT_BOOT_POLICY_REF,
            };
            use p256::ecdsa::signature::Signer;
            use p256::ecdsa::{Signature, SigningKey};
            use sha2::{Digest, Sha256};
            use std::path::Path;

            let out_dir = Path::new(arg(3));
            let tpm_spec = arg(4);
            let release = arg(5);
            let kernel_path = Path::new(arg(6));
            let kernel_bytes = std::fs::read(kernel_path).expect("read kernel fixture");
            let kernel_sha: [u8; 32] = Sha256::digest(&kernel_bytes).into();

            let sk_root = SigningKey::from_slice(&[0x11u8; 32]).unwrap();
            let sk_cat = SigningKey::from_slice(&[0x22u8; 32]).unwrap();
            let sk_plat = SigningKey::from_slice(&[0x33u8; 32]).unwrap();
            let sk_boot = SigningKey::from_slice(&[0x44u8; 32]).unwrap();

            let pem_root = verifying_key_to_pem(sk_root.verifying_key()).unwrap();
            let pem_cat = verifying_key_to_pem(sk_cat.verifying_key()).unwrap();
            let pem_plat = verifying_key_to_pem(sk_plat.verifying_key()).unwrap();
            let pem_boot = verifying_key_to_pem(sk_boot.verifying_key()).unwrap();

            let root_toml = format!(
                "schema = \"atrium-catalog-root/1\"\nname = \"Atrium\"\nversion = 1\nexpires = 2000000000\nthreshold = 1\n\
                 \n[[key]]\npem = \"\"\"\n{pem_root}\"\"\"\nroles = [\"root\"]\n\
                 \n[[key]]\npem = \"\"\"\n{pem_cat}\"\"\"\nroles = [\"catalog\"]\n\
                 \n[[key]]\npem = \"\"\"\n{pem_plat}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\n\
                 \n[[key]]\npem = \"\"\"\n{pem_boot}\"\"\"\nroles = [\"boot\"]\n"
            );
            std::fs::write(out_dir.join("root.toml"), &root_toml).expect("write root.toml");

            let manifest = BootManifest::new(
                release,
                vec![BootFile {
                    path: "/boot/kernel/kernel".into(),
                    sha256: kernel_sha,
                }],
                vec!["autoboot_delay".into(), "console".into()],
            )
            .expect("BootManifest::new");
            let signed = manifest.sign(&sk_boot).expect("manifest.sign");
            std::fs::write(out_dir.join("boot.manifest"), &signed.raw).expect("write boot.manifest");
            std::fs::write(out_dir.join("boot.manifest.sig"), signed.sig_line())
                .expect("write boot.manifest.sig");

            let bad_role_signed = manifest.sign(&sk_plat).expect("bad role sign");
            std::fs::write(out_dir.join("boot.manifest.bad_role.sig"), bad_role_signed.sig_line())
                .expect("write bad_role.sig");

            let bad_tunable_raw = format!(
                "atrium-boot-manifest/1\nrelease {release}\nfile /boot/kernel/kernel {}\nallow-tunable boot_single\n",
                hex_encode(&kernel_sha)
            );
            let bad_tunable_sig: Signature = sk_boot.sign(bad_tunable_raw.as_bytes());
            let bad_tunable_sig_line = format!(
                "{} {}\n",
                verifying_key_id_hex(sk_boot.verifying_key()).unwrap(),
                b64_encode(bad_tunable_sig.to_der().as_bytes())
            );
            std::fs::write(out_dir.join("boot.manifest.bad_tunable"), &bad_tunable_raw)
                .expect("write bad_tunable");
            std::fs::write(out_dir.join("boot.manifest.bad_tunable.sig"), &bad_tunable_sig_line)
                .expect("write bad_tunable.sig");

            let cfg = if tpm_spec.starts_with("unix:") || tpm_spec.starts_with("tcp:") {
                arcad::tpm::TpmConfig::Swtpm(tpm_spec.into())
            } else {
                arcad::tpm::TpmConfig::Device(tpm_spec.into())
            };
            let mut client = arcad::tpm::connect_transport(&cfg)
                .expect("connect transport")
                .expect("tpm present");
            let pcr_read = client.pcr_read(&pcr_selection(false).unwrap()).expect("pcr_read");
            let pcr4: [u8; 32] = pcr_read.digests[0].as_slice().try_into().expect("pcr4");

            let policy = BootPolicy::sign_for_manifest(
                &sk_boot,
                &manifest,
                &pcr4,
                None,
                DEFAULT_BOOT_POLICY_REF,
            )
            .expect("BootPolicy::sign_for_manifest");
            std::fs::write(out_dir.join("boot.policy"), policy.encode().unwrap())
                .expect("write boot.policy");

            let bad_policy = BootPolicy::sign_for_manifest(
                &sk_plat,
                &manifest,
                &pcr4,
                None,
                DEFAULT_BOOT_POLICY_REF,
            )
            .expect("bad BootPolicy");
            std::fs::write(out_dir.join("boot.policy.bad_role"), bad_policy.encode().unwrap())
                .expect("write boot.policy.bad_role");

            println!("PCR9_DIGEST={}", hex_encode(&manifest.pcr9_digest()));
            return ExitCode::SUCCESS;
        }
        c => {
            eprintln!("unknown command {c}");
            return ExitCode::from(2);
        }
    };
    println!("status={st} body={}", hex(&body));
    ExitCode::SUCCESS
}

/// `host` or `host:port` (443 by default).
fn host_port(a: &str) -> (&str, u16) {
    match a.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().unwrap_or(443)),
        None => (a, 443),
    }
}
