use std::process::{Command, Output};

fn vug(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vug"))
        .args(args)
        .output()
        .expect("run vug")
}

#[cfg(target_os = "linux")]
#[test]
fn help_text_matches_current_cli_contract() {
    let top = vug(&["--help"]);
    assert!(top.status.success());
    let top_text = String::from_utf8_lossy(&top.stdout);
    assert!(
        top_text.contains("Declarative user environments from signed Nix closures"),
        "{top_text}"
    );
    assert!(
        top_text.contains("version compare-versions only"),
        "{top_text}"
    );

    let lock = vug(&["record", "lock", "--help"]);
    assert!(lock.status.success());
    let lock_text = String::from_utf8_lossy(&lock.stdout);
    assert!(
        lock_text.contains("ID=STORE_PATH:EXECUTABLE[=DRV_PATH]"),
        "{lock_text}"
    );

    let plan = vug(&["home", "plan", "--help"]);
    assert!(plan.status.success());
    let plan_text = String::from_utf8_lossy(&plan.stdout);
    for needle in ["--file", "--lock", "--allow-protected"] {
        assert!(plan_text.contains(needle), "{needle}: {plan_text}");
    }

    let gc = vug(&["store", "gc", "--help"]);
    assert!(gc.status.success());
    let gc_text = String::from_utf8_lossy(&gc.stdout);
    for needle in ["--profile", "--keep", "--apply"] {
        assert!(gc_text.contains(needle), "{needle}: {gc_text}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn observe_os_cli_requires_a_store_path_and_json_output() {
    let help = vug(&["system", "observe-os", "help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--dry-activate"));
    let missing = vug(&["system", "observe-os"]);
    assert_eq!(missing.status.code(), Some(252));
    let invalid = vug(&["system", "observe-os", "--candidate", "./result"]);
    assert_eq!(invalid.status.code(), Some(254));
    assert!(invalid.stdout.is_empty());
    let text = vug(&[
        "system",
        "observe-os",
        "--candidate",
        "./result",
        "--output",
        "text",
    ]);
    assert_eq!(text.status.code(), Some(252));
}

fn compare(left: &str, right: &str) -> Output {
    vug(&[
        "version",
        "compare-versions",
        "--left",
        left,
        "--right",
        right,
    ])
}

fn ordering(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(0));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("stdout is JSON");
    value["Ordering"].as_str().expect("Ordering key").to_owned()
}

#[test]
fn compare_versions_json() {
    for (left, right, expected) in [
        ("1.2.10", "1.2.9", "Greater"),
        ("1.0", "1.00", "Equal"),
        ("1.0rc1", "1.0", "Less"),
        ("1.0.1", "1.0", "Greater"),
        ("1.0a", "1.0.1", "Less"),
        ("2.0", "1.99.99", "Greater"),
        ("1.0-beta", "1.0-rc", "Less"),
        ("", "", "Equal"),
        ("1_2", "1.2", "Equal"),
    ] {
        assert_eq!(
            ordering(&compare(left, right)),
            expected,
            "{left} vs {right}"
        );
    }
}

#[test]
fn compare_versions_json_shape() {
    let output = compare("1.2.10", "1.2.9");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "{\n  \"Ordering\": \"Greater\"\n}\n"
    );
}

#[test]
fn compare_versions_text_output() {
    let output = vug(&[
        "--output",
        "text",
        "version",
        "compare-versions",
        "--left",
        "1.2.10",
        "--right",
        "1.2.9",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Greater\n");
}

#[test]
fn compare_versions_table_output() {
    let output = vug(&[
        "--output",
        "table",
        "version",
        "compare-versions",
        "--left",
        "1.2.10",
        "--right",
        "1.2.9",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Ordering\nGreater\n"
    );
}

#[test]
fn file_input() {
    let path = std::env::temp_dir().join(format!("vug-test-left-{}", std::process::id()));
    std::fs::write(&path, "1.2.10").unwrap();
    let arg = format!("file://{}", path.display());
    assert_eq!(
        ordering(&vug(&[
            "version",
            "compare-versions",
            "--left",
            &arg,
            "--right",
            "1.2.9"
        ])),
        "Greater"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn missing_parameter_is_usage_error() {
    let output = vug(&["version", "compare-versions", "--left", "1.0"]);
    assert_eq!(output.status.code(), Some(252));
    assert!(output.stdout.is_empty());
}

#[test]
fn unknown_option_is_usage_error() {
    let output = vug(&["version", "compare-versions", "--bogus", "x"]);
    assert_eq!(output.status.code(), Some(252));
}

#[test]
fn missing_file_is_failure() {
    let output = vug(&[
        "version",
        "compare-versions",
        "--left",
        "file:///nonexistent/path",
        "--right",
        "1.0",
    ]);
    assert_eq!(output.status.code(), Some(254));
}

#[test]
fn help_at_every_level() {
    for args in [
        vec!["help"],
        vec!["--help"],
        vec!["version", "help"],
        vec!["version", "compare-versions", "help"],
        vec!["version", "compare-versions", "--help"],
        vec!["record", "verify-provenance", "help"],
        vec!["record", "check-tree", "help"],
    ] {
        let output = vug(&args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("Usage"));
    }
}

#[test]
fn version_flag() {
    let output = vug(&["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn debug_flag() {
    let output = vug(&[
        "--debug",
        "version",
        "compare-versions",
        "--left",
        "1.0",
        "--right",
        "1.1",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("left"));
}

#[test]
fn signatures_verify_only_with_the_right_key_and_message() {
    let (secret, public) = vug::sign::generate().expect("key pair");
    let (_, other) = vug::sign::generate().expect("key pair");
    let signature = vug::sign::sign(&secret, "key id").expect("sign");
    assert!(vug::sign::verify(&public, "key id", &signature));
    assert!(!vug::sign::verify(&public, "key other", &signature));
    assert!(!vug::sign::verify(&other, "key id", &signature));
    assert!(!vug::sign::verify(&public, "key id", ""));
    for (public, signature) in [
        (public.clone(), signature.to_uppercase()),
        (public.clone(), format!("{signature}\n")),
        (public.to_uppercase(), signature.clone()),
        (format!(" {public}"), signature.clone()),
    ] {
        assert!(!vug::sign::verify(&public, "key id", &signature));
    }
    // The identity point is a small-order key: its signature with R = identity
    // and S = 0 satisfies the verification equation for every message.
    let identity = format!("01{}", "00".repeat(31));
    let forged = format!("{identity}{}", "00".repeat(32));
    assert!(!vug::sign::verify(&identity, "key id", &forged));
    assert!(vug::sign::sign("short", "key id").is_err());
}

#[test]
fn policy_value_help_is_not_a_help_request() {
    let output = vug(&[
        "record",
        "verify-provenance",
        "--root",
        ".",
        "--input",
        "{}",
        "--policy",
        "help",
    ]);
    assert_eq!(output.status.code(), Some(254));
}

#[cfg(target_os = "linux")]
#[test]
fn registry_value_help_is_not_a_help_request() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_vug"))
        .current_dir(dir.path())
        .args([
            "record",
            "lock",
            "--signing-key",
            "key",
            "--registry",
            "help",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(254), "{output:?}");
}

#[cfg(unix)]
#[test]
fn path_arguments_accept_non_utf8_without_panicking() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let name = OsStr::from_bytes(b"registry-\xff");
    let created = std::fs::create_dir(dir.path().join(name)).is_ok();
    let output = Command::new(env!("CARGO_BIN_EXE_vug"))
        .current_dir(dir.path())
        .args(["record", "check-tree", "--root"])
        .arg(name)
        .output()
        .unwrap();
    if created {
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    } else {
        assert_ne!(output.status.code(), Some(101), "{output:?}");
    }

    let output = Command::new(env!("CARGO_BIN_EXE_vug"))
        .args(["version", "compare-versions", "--right", "1", "--left"])
        .arg(name)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(252), "{output:?}");
}

#[test]
fn check_tree_accepts_an_empty_registry() {
    let root = tempfile::tempdir().unwrap();
    let args = [
        "record",
        "check-tree",
        "--root",
        root.path().to_str().unwrap(),
    ];
    let check = || {
        let output = vug(&args);
        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["Packages"], 0);
        assert_eq!(report["Versions"], 0);
    };
    check();
    std::fs::create_dir(root.path().join("packages")).unwrap();
    check();
}

#[test]
fn check_tree_rejects_nix_output_records() {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("packages/he/hello");
    std::fs::create_dir_all(package.join("versions")).unwrap();
    std::fs::write(
        package.join("package.star"),
        r#"PACKAGE = {
    "schema_version": 1, "name": "hello", "license": "GPL-3.0-or-later",
    "visibility": "public", "reason": "fast-lane", "recipe": "nix-package",
    "nix_system": "x86_64-linux", "nix_attribute": ["hello"], "outputs": ["out"],
    "upstream": {"sources": ["https://example.org/hello/"]},
}
"#,
    )
    .unwrap();
    std::fs::write(
        package.join("versions/1.star"),
        r#"RECORD = {
    "schema_version": 1, "version": "1",
    "build": {
        "kind": "nix-output", "nix_system": "x86_64-linux",
        "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
        "nix_attribute": ["hello"], "outputs": ["out"],
    },
}
"#,
    )
    .unwrap();
    let output = vug(&[
        "record",
        "check-tree",
        "--root",
        root.path().to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("unknown field `build`"));
    for (format, report) in [
        ("table", "Packages\tVersions\n1\t0\n"),
        ("text", "Packages: 1\nVersions: 0\n"),
    ] {
        let output = vug(&[
            "record",
            "check-tree",
            "--root",
            root.path().to_str().unwrap(),
            "--output",
            format,
        ]);
        assert_eq!(output.status.code(), Some(254), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), report);
        assert!(String::from_utf8_lossy(&output.stderr).contains("unknown field `build`"));
    }
}
