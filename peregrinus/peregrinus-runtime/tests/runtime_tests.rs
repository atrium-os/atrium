use std::ffi::CString;

use libc::c_char;
use peregrinus::peregrinus_run_bundle;

#[test]
fn ffi_rejects_null_and_invalid_inputs() {
    assert_ne!(peregrinus_run_bundle(std::ptr::null(), 0, std::ptr::null()), 0);
    let empty = CString::new("").unwrap();
    assert_ne!(peregrinus_run_bundle(empty.as_ptr(), 0, std::ptr::null()), 0);
    let valid = CString::new("/nonexistent/peregrinus.toml").unwrap();
    assert_ne!(peregrinus_run_bundle(valid.as_ptr(), -1, std::ptr::null()), 0);
    assert_ne!(peregrinus_run_bundle(valid.as_ptr(), 1, std::ptr::null()), 0);
    assert_ne!(peregrinus_run_bundle(valid.as_ptr(), 5000, std::ptr::null()), 0);

    // Misaligned non-null argv pointer must fail closed before slice::from_raw_parts.
    if std::mem::align_of::<*const c_char>() > 1 {
        let buf = [0u8; 32];
        // SAFETY: `buf.as_ptr().add(1)` is within `buf` and intentionally offset by 1 byte
        // so it is misaligned for `*const c_char`; `peregrinus_run_bundle` must reject it
        // without dereferencing.
        let misaligned = unsafe { buf.as_ptr().add(1) } as *const *const c_char;
        assert_ne!(peregrinus_run_bundle(valid.as_ptr(), 1, misaligned), 0);
    }
}

#[test]
fn ffi_runs_cli_bundle_with_overlay_write_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let toml_path = dir.path().join("peregrinus.toml");
    std::fs::write(
        &toml_path,
        r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/tool.exe"
args = ["--print=runtime-ok", "--write=overlay/out.txt"]
"#,
    )
    .unwrap();

    let c_toml = CString::new(toml_path.to_str().unwrap()).unwrap();
    let a0 = CString::new("launch").unwrap();
    let a1 = CString::new("--exit=7").unwrap();
    let ptrs: [*const c_char; 2] = [a0.as_ptr(), a1.as_ptr()];

    let rc = peregrinus_run_bundle(c_toml.as_ptr(), 2, ptrs.as_ptr());
    assert_eq!(rc, 7);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("overlay/out.txt")).unwrap(),
        "runtime-ok\n"
    );
}
