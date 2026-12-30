use peregrinus_manifest::{
    AppearancePolicy, Display, IsolationMode, Limits, ManifestError, Mode, PeregrinusManifest,
    Target, MAX_ARGS, MAX_ARG_BYTES, MAX_GUEST_MEM_MIB, MAX_JIT_CACHE_MIB, MAX_LOGICAL_DIM,
    MAX_MANIFEST_BYTES, MAX_PATH_BYTES, MAX_PROCESSES, MAX_THREADS,
};

#[test]
fn valid_minimal_and_full_manifests() {
    let minimal = r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/app.exe"
"#;
    let m = PeregrinusManifest::parse(minimal).unwrap();
    assert_eq!(m.schema, 1);
    assert_eq!(m.target, Target::WindowsX86_64);
    assert_eq!(m.mode, Mode::Cli);
    assert_eq!(m.isolation, IsolationMode::InProcess);
    assert_eq!(m.appearance, AppearancePolicy::FollowSystem);
    assert_eq!(m.entrypoint, "guest/app.exe");
    assert_eq!(m.guest_image, None);
    assert!(m.args.is_empty());
    assert_eq!(m.limits, Limits::default());
    assert_eq!(m.display, Display::default());

    let full = r#"
schema = 1
target = "linux-x86_64"
mode = "gui"
entrypoint = "usr/bin/editor"
guest_image = "guest/rootfs.tar"
args = ["--no-sandbox", "--file"]

[limits]
guest_mem_mib = 1024
jit_cache_mib = 128
max_threads = 32
max_processes = 4

[display]
logical_width = 1920
logical_height = 1080
client_decorations = true
hidpi_aware = false
"#;
    let m = PeregrinusManifest::parse(full).unwrap();
    assert_eq!(m.target, Target::LinuxX86_64);
    assert_eq!(m.mode, Mode::Gui);
    assert_eq!(m.appearance, AppearancePolicy::FollowSystem);
    assert_eq!(m.guest_image.as_deref(), Some("guest/rootfs.tar"));
    assert_eq!(m.args, vec!["--no-sandbox", "--file"]);
    assert_eq!(m.limits.guest_mem_mib, 1024);
    assert_eq!(m.limits.jit_cache_mib, 128);
    assert_eq!(m.limits.max_threads, 32);
    assert_eq!(m.limits.max_processes, 4);
    assert_eq!(m.display.logical_width, 1920);
    assert_eq!(m.display.logical_height, 1080);
    assert!(m.display.client_decorations);
    assert!(!m.display.hidpi_aware);
}

#[test]
fn rejects_unknown_keys_at_every_table_level() {
    let top_unknown = r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/app.exe"
sneaky = true
"#;
    assert!(matches!(
        PeregrinusManifest::parse(top_unknown),
        Err(ManifestError::Toml(_))
    ));

    let limits_unknown = r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/app.exe"

[limits]
guest_mem_mib = 256
unlimited = true
"#;
    assert!(matches!(
        PeregrinusManifest::parse(limits_unknown),
        Err(ManifestError::Toml(_))
    ));

    let display_unknown = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
entrypoint = "guest/app.exe"

[display]
fullscreen_grab = true
"#;
    assert!(matches!(
        PeregrinusManifest::parse(display_unknown),
        Err(ManifestError::Toml(_))
    ));
}

#[test]
fn rejects_bad_paths_in_entrypoint_and_guest_image() {
    let bad_paths = [
        "",
        "../escape.exe",
        "guest/../../etc/passwd",
        "./guest/app.exe",
        "guest/./app.exe",
        "/usr/bin/app",
        "guest//app.exe",
        "guest/",
        "guest\\app.exe",
        "C:app.exe",
    ];
    for p in bad_paths {
        let toml_entry = format!(
            "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = {:?}\n",
            p
        );
        assert!(
            matches!(
                PeregrinusManifest::parse(&toml_entry),
                Err(ManifestError::InvalidPath {
                    field: "entrypoint",
                    ..
                })
            ),
            "expected entrypoint rejection for {p:?}"
        );

        let toml_img = format!(
            "schema = 1\ntarget = \"linux-x86_64\"\nmode = \"cli\"\nentrypoint = \"bin/app\"\nguest_image = {:?}\n",
            p
        );
        assert!(
            matches!(
                PeregrinusManifest::parse(&toml_img),
                Err(ManifestError::InvalidPath {
                    field: "guest_image",
                    ..
                })
            ),
            "expected guest_image rejection for {p:?}"
        );
    }

    // NUL byte inside TOML string using valid TOML \u0000 escape.
    let nul_entry = "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"guest/app\\u0000.exe\"\n";
    assert!(matches!(
        PeregrinusManifest::parse(nul_entry),
        Err(ManifestError::InvalidPath {
            field: "entrypoint",
            ..
        })
    ));

    let long_path = "a".repeat(MAX_PATH_BYTES + 1);
    let toml_long = format!(
        "schema = 1\ntarget = \"linux-x86_64\"\nmode = \"cli\"\nentrypoint = {:?}\n",
        long_path
    );
    assert!(matches!(
        PeregrinusManifest::parse(&toml_long),
        Err(ManifestError::InvalidPath {
            field: "entrypoint",
            ..
        })
    ));
}

#[test]
fn rejects_bad_schema_target_mode_limits_display_and_args() {
    // Bad schema.
    let bad_schema = r#"
schema = 2
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/app.exe"
"#;
    assert!(matches!(
        PeregrinusManifest::parse(bad_schema),
        Err(ManifestError::UnsupportedSchema(2))
    ));

    // Bad target.
    let bad_target = r#"
schema = 1
target = "macos-arm64"
mode = "cli"
entrypoint = "guest/app"
"#;
    assert!(matches!(
        PeregrinusManifest::parse(bad_target),
        Err(ManifestError::Toml(_))
    ));

    // Oversized manifest.
    let huge = " ".repeat(MAX_MANIFEST_BYTES + 1);
    assert!(matches!(
        PeregrinusManifest::parse(&huge),
        Err(ManifestError::ManifestTooLarge)
    ));

    // Limits exceeding ceilings.
    let mem_over = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\n[limits]\nguest_mem_mib = {}\n",
        MAX_GUEST_MEM_MIB + 1
    );
    assert!(matches!(
        PeregrinusManifest::parse(&mem_over),
        Err(ManifestError::LimitOutOfRange {
            field: "limits.guest_mem_mib",
            ..
        })
    ));

    let jit_zero = "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\n[limits]\njit_cache_mib = 0\n";
    assert!(matches!(
        PeregrinusManifest::parse(jit_zero),
        Err(ManifestError::LimitOutOfRange {
            field: "limits.jit_cache_mib",
            ..
        })
    ));

    let threads_over = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\n[limits]\nmax_threads = {}\n",
        MAX_THREADS + 1
    );
    assert!(matches!(
        PeregrinusManifest::parse(&threads_over),
        Err(ManifestError::LimitOutOfRange {
            field: "limits.max_threads",
            ..
        })
    ));

    let procs_over = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\n[limits]\nmax_processes = {}\n",
        MAX_PROCESSES + 1
    );
    assert!(matches!(
        PeregrinusManifest::parse(&procs_over),
        Err(ManifestError::LimitOutOfRange {
            field: "limits.max_processes",
            ..
        })
    ));

    // Clamping helper bounds out-of-range limits cleanly.
    let clamped = Limits {
        guest_mem_mib: u32::MAX,
        jit_cache_mib: 0,
        max_threads: u32::MAX,
        max_processes: 0,
    }
    .clamped();
    assert_eq!(clamped.guest_mem_mib, MAX_GUEST_MEM_MIB);
    assert_eq!(clamped.jit_cache_mib, 4);
    assert_eq!(clamped.max_threads, MAX_THREADS);
    assert_eq!(clamped.max_processes, 1);
    assert!(clamped.validate().is_ok());

    // Display zero / over ceiling.
    let bad_disp = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nentrypoint = \"a.exe\"\n[display]\nlogical_width = {}\n",
        MAX_LOGICAL_DIM + 1
    );
    assert!(matches!(
        PeregrinusManifest::parse(&bad_disp),
        Err(ManifestError::LimitOutOfRange {
            field: "display.logical_width",
            ..
        })
    ));
    let zero_h = "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nentrypoint = \"a.exe\"\n[display]\nlogical_height = 0\n";
    assert!(matches!(
        PeregrinusManifest::parse(zero_h),
        Err(ManifestError::LimitOutOfRange {
            field: "display.logical_height",
            ..
        })
    ));

    // Args: NUL byte, too many args, too long arg.
    let nul_arg = "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\nargs = [\"ok\", \"bad\\u0000arg\"]\n";
    assert!(matches!(
        PeregrinusManifest::parse(nul_arg),
        Err(ManifestError::InvalidArgs(_))
    ));

    let many_args = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\nargs = [{}]\n",
        vec!["\"x\""; MAX_ARGS + 1].join(", ")
    );
    assert!(matches!(
        PeregrinusManifest::parse(&many_args),
        Err(ManifestError::InvalidArgs(_))
    ));

    let long_arg = format!(
        "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"cli\"\nentrypoint = \"a.exe\"\nargs = [{:?}]\n",
        "z".repeat(MAX_ARG_BYTES + 1)
    );
    assert!(matches!(
        PeregrinusManifest::parse(&long_arg),
        Err(ManifestError::InvalidArgs(_))
    ));

    let _ = MAX_JIT_CACHE_MIB;
}

#[test]
fn isolation_mode_parses_default_worker_and_rejects_invalid() {
    let default_toml = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
entrypoint = "guest/app.exe"
"#;
    let m_default = PeregrinusManifest::parse(default_toml).unwrap();
    assert_eq!(m_default.isolation, IsolationMode::InProcess);

    let in_proc_toml = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
isolation = "in-process"
entrypoint = "guest/app.exe"
"#;
    let m_in_proc = PeregrinusManifest::parse(in_proc_toml).unwrap();
    assert_eq!(m_in_proc.isolation, IsolationMode::InProcess);

    let worker_toml = r#"
schema = 1
target = "linux-x86_64"
mode = "cli"
isolation = "worker"
entrypoint = "guest/tool"
"#;
    let m_worker = PeregrinusManifest::parse(worker_toml).unwrap();
    assert_eq!(m_worker.isolation, IsolationMode::Worker);

    let bad_toml = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
isolation = "sandbox"
entrypoint = "guest/app.exe"
"#;
    assert!(matches!(
        PeregrinusManifest::parse(bad_toml),
        Err(ManifestError::Toml(_))
    ));
}

#[test]
fn appearance_policy_parses_default_override_and_rejects_invalid() {
    let default_toml = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
entrypoint = "guest/app.exe"
"#;
    let m_default = PeregrinusManifest::parse(default_toml).unwrap();
    assert_eq!(m_default.appearance, AppearancePolicy::FollowSystem);

    let follow_toml = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
appearance = "follow-system"
entrypoint = "guest/app.exe"
"#;
    let m_follow = PeregrinusManifest::parse(follow_toml).unwrap();
    assert_eq!(m_follow.appearance, AppearancePolicy::FollowSystem);

    let light_toml = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
appearance = "light-only"
entrypoint = "guest/app.exe"
"#;
    let m_light = PeregrinusManifest::parse(light_toml).unwrap();
    assert_eq!(m_light.appearance, AppearancePolicy::LightOnly);

    // Invalid string values, wrong casing, and wrong types fail closed.
    for bad_line in [
        r#"appearance = "dark-only""#,
        r#"appearance = "LightOnly""#,
        r#"appearance = "FollowSystem""#,
        r#"appearance = "follow_system""#,
        r#"appearance = "light_only""#,
        r#"appearance = """#,
        r#"appearance = 0"#,
        r#"appearance = true"#,
    ] {
        let bad_toml = format!(
            "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\n{bad_line}\nentrypoint = \"guest/app.exe\"\n"
        );
        assert!(
            matches!(
                PeregrinusManifest::parse(&bad_toml),
                Err(ManifestError::Toml(_))
            ),
            "expected TOML rejection for {bad_line}"
        );
    }

    // Misplaced under [display] must be rejected by deny_unknown_fields.
    let misplaced = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
entrypoint = "guest/app.exe"

[display]
appearance = "light-only"
"#;
    assert!(matches!(
        PeregrinusManifest::parse(misplaced),
        Err(ManifestError::Toml(_))
    ));

    // Unknown top-level sibling alongside valid appearance must still be rejected.
    let unknown_sibling = r#"
schema = 1
target = "windows-x86_64"
mode = "gui"
appearance = "light-only"
theme = "dark"
entrypoint = "guest/app.exe"
"#;
    assert!(matches!(
        PeregrinusManifest::parse(unknown_sibling),
        Err(ManifestError::Toml(_))
    ));

    // Serialize -> parse round-trip preserves both AppearancePolicy variants.
    let follow_encoded = toml::to_string(&m_follow).unwrap();
    assert!(
        follow_encoded.contains("appearance = \"follow-system\""),
        "unexpected encoded TOML:\n{follow_encoded}"
    );
    assert_eq!(PeregrinusManifest::parse(&follow_encoded).unwrap(), m_follow);

    let light_encoded = toml::to_string(&m_light).unwrap();
    assert!(
        light_encoded.contains("appearance = \"light-only\""),
        "unexpected encoded TOML:\n{light_encoded}"
    );
    assert_eq!(PeregrinusManifest::parse(&light_encoded).unwrap(), m_light);
}
