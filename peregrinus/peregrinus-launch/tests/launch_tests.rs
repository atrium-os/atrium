use std::process::Command;

#[test]
fn launch_binary_runs_and_fails_closed_without_root_manifest() {
    // Running the compiled `launch` binary on the host looks for `/peregrinus.toml`,
    // which does not exist on the Mac/dev host, so it must exit non-zero cleanly
    // without crashing or panicking.
    let bin = env!("CARGO_BIN_EXE_launch");
    let out = Command::new(bin).output().expect("spawn launch binary");
    assert!(!out.status.success(), "must fail closed when /peregrinus.toml is missing");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("peregrinus-runtime") || stderr.contains("peregrinus.toml"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn worker_binary_runs_and_fails_closed_without_root_manifest() {
    let bin = env!("CARGO_BIN_EXE_vaahana-worker");
    let out = Command::new(bin).output().expect("spawn vaahana-worker binary");
    assert!(
        !out.status.success(),
        "vaahana-worker must fail closed when /peregrinus.toml is missing"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("peregrinus-runtime") || stderr.contains("peregrinus.toml"),
        "unexpected stderr: {stderr}"
    );
}
