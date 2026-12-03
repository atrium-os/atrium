//! Running the converter process from an app (§5.2): the foreign file goes
//! in on stdin (after the password, when there is one), the native file
//! comes back on stdout and the fidelity notes on stderr.
//!
//! A password-protected file is decrypted inside the converter, after it
//! has sandboxed itself, so the app never parses the encrypted container.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The longest password passed to the converter, in bytes.
pub const MAX_PASSWORD: usize = 1024;

/// Why a conversion gave no document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertError {
    /// The file is password-protected and no password was given.
    NeedsPassword,
    /// The password given doesn't open it.
    WrongPassword,
    /// Anything else, in words.
    Failed(String),
}

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConvertError::NeedsPassword => write!(f, "it is protected with a password"),
            ConvertError::WrongPassword => write!(f, "that password doesn't open it"),
            ConvertError::Failed(w) => write!(f, "{w}"),
        }
    }
}

/// The lines the converter writes on stderr when a password is the matter.
pub const NEEDS_PASSWORD: &str = "needs-password";
pub const WRONG_PASSWORD: &str = "wrong-password";

/// The converter's program: `OFFICINA_CONVERT`, else next to this
/// program, else on the path.
pub fn converter() -> PathBuf {
    std::env::var_os("OFFICINA_CONVERT").map(PathBuf::from).unwrap_or_else(|| {
        let here = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("officina-convert")));
        here.filter(|p| p.exists()).unwrap_or_else(|| PathBuf::from("officina-convert"))
    })
}

/// What goes on the converter's stdin before the file when there is a
/// password: its length (u32, little-endian) and its UTF-8 bytes.
pub fn password_prefix(password: &str) -> Vec<u8> {
    let p = password.as_bytes();
    let p = &p[..p.len().min(MAX_PASSWORD)];
    let mut v = (p.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(p);
    v
}

/// Runs `officina-convert KIND` over `data`: the native file and the
/// fidelity notes, in words.
///
/// An installed app that declares the `convert` worker runs it that way
/// (a jail of its own, dev-tools-plan.md M5); otherwise, as in development
/// and tests, it is a child process.
pub fn convert(kind: &str, data: &[u8], password: Option<&str>) -> Result<(Vec<u8>, Vec<String>), ConvertError> {
    let t = std::time::Instant::now();
    let r = convert_in(kind, data, password);
    // One line per conversion, for open-time measurements.
    eprintln!("officina: converted {} KB of {kind} in {:.0} ms", data.len() / 1024, t.elapsed().as_secs_f64() * 1000.0);
    r
}

fn convert_in(kind: &str, data: &[u8], password: Option<&str>) -> Result<(Vec<u8>, Vec<String>), ConvertError> {
    if std::env::var_os("OFFICINA_CONVERT").is_none() {
        if let Some(w) = atrium_worker::Workers::get().ok().filter(|w| w.has(WORKER)) {
            let mut p = w.spawn_stdio(WORKER)
                .map_err(|e| ConvertError::Failed(format!("the converter didn't start: {e}")))?;
            let mut head = format!("{kind}{}\n", if password.is_some() { " --password" } else { "" }).into_bytes();
            head.extend(password.map(password_prefix).unwrap_or_default());
            let (stdin, stdout, err) = (p.stdin.take().expect("piped"), p.stdout.take().expect("piped"), p.stderr.take().expect("piped"));
            return finish(stdin, stdout, err, head, data, move || p.wait() == Some(0));
        }
    }
    let exe = converter();
    let mut cmd = Command::new(&exe);
    cmd.arg(kind);
    if password.is_some() {
        cmd.arg("--password");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ConvertError::Failed(format!("the converter ({}) didn't start: {e}", exe.display())))?;
    let stdin = child.stdin.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let prefix = password.map(password_prefix).unwrap_or_default();
    finish(stdin, stdout, err, prefix, data, move || child.wait().is_ok_and(|s| s.success()))
}

/// The worker's name in the app's `[[workers]]`.
pub const WORKER: &str = "convert";

/// Feed the converter `prefix` then `data`, and read its file and notes;
/// `wait` says whether it ended well. A converter that wrote `done` last has
/// ended well whatever its end costs: `wait` then runs on a thread of its
/// own, so a jail's teardown doesn't hold up the document.
fn finish(mut stdin: impl Write + Send, mut stdout: impl Read, mut err: impl Read + Send, prefix: Vec<u8>, data: &[u8],
          wait: impl FnOnce() -> bool + Send + 'static) -> Result<(Vec<u8>, Vec<String>), ConvertError> {
    std::thread::scope(|sc| {
        sc.spawn(move || {
            let _ = stdin.write_all(&prefix).and_then(|_| stdin.write_all(data));
        });
        let e = sc.spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        });
        let mut out = Vec::new();
        let r = stdout.read_to_end(&mut out);
        let errs = e.join().unwrap_or_default();
        let done = errs.lines().last() == Some("done");
        let status = if done {
            std::thread::spawn(move || {
                let _ = wait();
            });
            true
        } else {
            wait()
        };
        let mut notes = Vec::new();
        let mut failure = None;
        for l in errs.lines() {
            if let Some(n) = l.strip_prefix("note\t") {
                if let Some((kind, count, what, ex)) = crate::report::Report::parse_line(n) {
                    let ex = if ex.is_empty() { String::new() } else { format!(" (e.g. {ex})") };
                    notes.push(if count == 1 { format!("{}: {what}{ex}", kind.word()) } else { format!("{}: {count} × {what}{ex}", kind.word()) });
                }
            } else if let Some(w) = l.strip_prefix("error\t") {
                failure = Some(match w {
                    NEEDS_PASSWORD => ConvertError::NeedsPassword,
                    WRONG_PASSWORD => ConvertError::WrongPassword,
                    w => ConvertError::Failed(w.to_string()),
                });
            }
        }
        match (r, status) {
            (Ok(_), true) => Ok((out, notes)),
            _ => Err(failure.unwrap_or_else(|| ConvertError::Failed("the converter stopped".into()))),
        }
    })
}

/// A file in `kind` (docx, xlsx, xlsm, pptx, vsdx, odt, ods, odp, odg), as
/// written, protected with `password`: Agile encryption for OOXML/OPC,
/// AES-256-CBC parts for ODF.
pub fn protect(kind: &str, file: &[u8], password: &str) -> Result<Vec<u8>, crate::crypt::CryptError> {
    match kind {
        "odt" | "ods" | "odp" | "odg" => crate::odfcrypt::encrypt(file, password),
        _ => Ok(crate::crypt::encrypt(file, password)),
    }
}

#[cfg(feature = "read")]
/// `input` (a foreign file, as read) opened for a reader of `kind`:
/// decrypted when it is password-protected. Runs in the converter, after
/// it has sandboxed itself. The error is the stderr line's text.
pub fn unprotect(kind: &str, input: Vec<u8>, password: Option<&str>) -> Result<Vec<u8>, String> {
    use crate::crypt::CryptError;
    if matches!(kind, "xls" | "doc" | "ppt" | "svg" | "vdx" | "vsd" | "mmd" | "dot" | "drawio" | "puml" | "plantuml" | "d2" | "excalidraw") {
        // The binary formats encrypt in their own way (their readers decrypt),
        // and SVG/VDX/VSD/MMD/DOT/DRAWIO/PUML/D2/EXCALIDRAW have no OOXML/ODF container encryption.
        return Ok(input);
    }
    let odf = matches!(kind, "odt" | "ods" | "odp" | "odg");
    let locked = if odf { crate::odfcrypt::is_encrypted_odf(&input) } else { crate::crypt::is_encrypted_ooxml(&input) };
    if !locked {
        return Ok(input);
    }
    let Some(pw) = password else { return Err(NEEDS_PASSWORD.into()) };
    let r = if odf { crate::odfcrypt::decrypt(&input, pw) } else { crate::crypt::decrypt(&input, pw) };
    r.map_err(|e| match e {
        CryptError::WrongPassword => WRONG_PASSWORD.into(),
        e => e.to_string(),
    })
}

#[cfg(all(test, feature = "read"))]
mod tests {
    use super::*;

    #[test]
    fn odg_uses_odf_encryption_and_svg_skips_probe() {
        let doc = officina_diagram::model::Diagram::new();
        let plain_odg = crate::odg::write(&doc, Vec::new()).unwrap();
        let enc_odg = protect("odg", &plain_odg, "secret").unwrap();
        assert!(crate::odfcrypt::is_encrypted_odf(&enc_odg));
        assert_eq!(unprotect("odg", enc_odg.clone(), None).unwrap_err(), NEEDS_PASSWORD);
        assert_eq!(unprotect("odg", enc_odg.clone(), Some("wrong")).unwrap_err(), WRONG_PASSWORD);
        let dec_odg = unprotect("odg", enc_odg, Some("secret")).unwrap();
        let (rt, _) = crate::odg::read(&dec_odg).unwrap();
        assert_eq!(rt.pages.len(), 1);

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"/>".to_vec();
        assert_eq!(unprotect("svg", svg.clone(), None).unwrap(), svg);

        let vdx = b"<VisioDocument xmlns=\"http://schemas.microsoft.com/visio/2003/core\"/>".to_vec();
        assert_eq!(unprotect("vdx", vdx.clone(), None).unwrap(), vdx);

        let vsd = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1visio".to_vec();
        assert_eq!(unprotect("vsd", vsd.clone(), None).unwrap(), vsd);

        let mmd = b"flowchart TD\n  A --> B\n".to_vec();
        assert_eq!(unprotect("mmd", mmd.clone(), None).unwrap(), mmd);

        let dot = b"digraph G { a -> b; }\n".to_vec();
        assert_eq!(unprotect("dot", dot.clone(), None).unwrap(), dot);

        let drawio = b"<mxfile><diagram id=\"p1\" name=\"Page-1\"><mxGraphModel><root><mxCell id=\"0\"/><mxCell id=\"1\" parent=\"0\"/></root></mxGraphModel></diagram></mxfile>".to_vec();
        assert_eq!(unprotect("drawio", drawio.clone(), None).unwrap(), drawio);

        let puml = b"@startuml\n[API] --> [DB]\n@enduml\n".to_vec();
        assert_eq!(unprotect("puml", puml.clone(), None).unwrap(), puml);
        assert_eq!(unprotect("plantuml", puml.clone(), None).unwrap(), puml);

        let d2 = b"direction: right\napi -> db: SQL\n".to_vec();
        assert_eq!(unprotect("d2", d2.clone(), None).unwrap(), d2);

        let excalidraw = br#"{"type":"excalidraw","version":2,"elements":[]}"#.to_vec();
        assert_eq!(unprotect("excalidraw", excalidraw.clone(), None).unwrap(), excalidraw);
    }

    #[test]
    fn vsdx_variants_protect_and_unprotect() {
        let doc = officina_diagram::model::Diagram::new();
        let plain = crate::vsdx::write(&doc, Vec::new()).unwrap();
        for kind in ["vsdx", "vstx", "vsdm", "vstm"] {
            let enc = protect(kind, &plain, "pw").unwrap();
            assert_eq!(unprotect(kind, enc.clone(), None).unwrap_err(), NEEDS_PASSWORD);
            let dec = unprotect(kind, enc, Some("pw")).unwrap();
            assert_eq!(dec, plain);
        }
    }
}
