//! The app of scripts/trust-store-vm-check.sh: prints the root certificates its jail has
//! (`ABSENT` if there is no such file) and tries to write to them. Installed as `hold` it then
//! stays for a while, so the check can look at its jail.
use std::io::Write;

fn main() {
    let store = "/etc/ssl/cert.pem";
    let mut out = std::io::stdout();
    match std::fs::read(store) {
        Ok(b) => {
            out.write_all(&b).expect("write the output");
            let w = std::fs::OpenOptions::new().append(true).open(store);
            eprintln!("append: {}", w.map_or_else(|e| format!("refused ({e})"), |_| "WRITTEN".into()));
            let r = std::fs::rename(store, "/etc/ssl/other.pem").or_else(|_| std::fs::remove_file(store));
            eprintln!("replace: {}", r.map_or_else(|e| format!("refused ({e})"), |()| "WRITTEN".into()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("ABSENT"),
        Err(e) => println!("unreadable: {e}"),
    }
    out.flush().expect("flush the output");
    if std::env::args().next().is_some_and(|a| a.ends_with("/hold")) {
        std::thread::sleep(std::time::Duration::from_secs(8));
    }
}
