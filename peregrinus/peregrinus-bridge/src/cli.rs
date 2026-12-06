//! Headless `mode = "cli"` runner that skips `frescod` and passes stdio/exit code cleanly.

use std::io::Write;
use std::path::Path;

use peregrinus_manifest::{Mode, PeregrinusManifest};

use crate::error::BridgeError;

/// Abstract CLI guest runner so tests and backends (`mock-guest` or `vaahana-engine`)
/// share one validated execution path without touching `frescod`.
pub trait CliGuestBackend {
    fn execute_cli(
        &mut self,
        manifest: &PeregrinusManifest,
        bundle_root: &Path,
        args: &[String],
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<i32, BridgeError>;
}

/// Run a `mode = "cli"` bundle without opening any Fresco, Tabula, or Lyra display sockets.
pub fn run_cli_bundle(
    manifest: &PeregrinusManifest,
    bundle_root: &Path,
    extra_args: &[String],
    backend: &mut dyn CliGuestBackend,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32, BridgeError> {
    if manifest.mode != Mode::Cli {
        return Err(BridgeError::Invalid("run_cli_bundle requires mode = \"cli\""));
    }
    manifest
        .validate()
        .map_err(|e| BridgeError::Execution(format!("invalid peregrinus.toml: {e}")))?;

    let mut combined_args = manifest.args.clone();
    for arg in extra_args {
        if arg.contains('\0') {
            return Err(BridgeError::Invalid("NUL byte in CLI argument"));
        }
        combined_args.push(arg.clone());
    }

    backend.execute_cli(manifest, bundle_root, &combined_args, stdout, stderr)
}
