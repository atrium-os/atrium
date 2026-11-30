//! `atrium-tpm` CLI — probe TPM 2.0 availability, interface, firmware, PCR banks, and tier.

use std::process::ExitCode;

use atrium_tpm::probe_system;

fn usage() {
    eprintln!("usage: atrium-tpm probe [--swtpm <UNIX_OR_TCP_SPEC>]");
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let Some(subcmd) = args.get(1).map(String::as_str) else {
        usage();
        return ExitCode::from(2);
    };

    if subcmd != "probe" {
        usage();
        return ExitCode::from(2);
    }

    let mut swtpm_spec: Option<&str> = None;
    let mut i = 2;
    while i < args.len() {
        match args.get(i).map(String::as_str) {
            Some("--swtpm") => {
                let Some(val) = args.get(i + 1).map(String::as_str) else {
                    eprintln!("atrium-tpm: --swtpm requires an endpoint argument");
                    return ExitCode::from(2);
                };
                swtpm_spec = Some(val);
                i += 2;
            }
            Some(other) => {
                eprintln!("atrium-tpm: unknown option '{other}'");
                usage();
                return ExitCode::from(2);
            }
            None => break,
        }
    }

    match probe_system(swtpm_spec) {
        Ok(report) => {
            print!("{}", report.format_text());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("atrium-tpm probe failed: {e}");
            ExitCode::FAILURE
        }
    }
}
