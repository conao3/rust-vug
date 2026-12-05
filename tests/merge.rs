use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

const PACKAGE_PATH: &str = "packages/he/hello/package.star";
const PACKAGE: &str = r#"{
  "schema_version": 1, "name": "hello", "license": "GPL-3.0-or-later",
  "visibility": "public", "reason": "fast-lane", "recipe": "recipes/hello.nix",
  "nix_system": "x86_64-linux", "nix_attribute": ["hello"], "outputs": ["out"],
  "upstream": {"sources": ["https://example.org/dist/"]}
}"#;
const VERSION_PATH: &str = "packages/he/hello/versions/1.star";
const VERSION: &str = r#"{
  "schema_version": 1,
  "version": "1",
  "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
  "source": {"url": "https://example.org/dist/hello-1.tar.gz",
             "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}
}"#;
const PACKAGE_CHECKS: [(u8, &str); 7] = [
    (1, "hello"),
    (3, "hello"),
    (4, "hello"),
    (5, "hello"),
    (6, "hello"),
    (7, "hello"),
    (8, "hello"),
];

fn request(path: &str, before: Value, after: Value, targets: &[(u8, &str)]) -> Value {
    let identity = json!({
        "base_sha": "1".repeat(40),
        "head_sha": "2".repeat(40),
        "tree_oid": "3".repeat(40),
        "policy_digest": "4".repeat(64),
    });
    let required: Vec<_> = targets
        .iter()
        .map(|(check, target)| json!({"check": check, "target": target}))
        .collect();
    let results: Vec<_> = targets
        .iter()
        .map(|(check, target)| {
            json!({"identity": identity, "check": check, "target": target, "status": "passed"})
        })
        .collect();
    json!({
        "schema_version": 1,
        "identity": identity,
        "core_packages": [],
        "changes": [{"path": path, "before": before, "after": after}],
        "required_checks": required,
        "results": results,
    })
}

fn blob(text: &str) -> Value {
    json!({"mode": "100644", "evaluated": serde_json::from_str::<Value>(text).unwrap()})
}

fn version_request(before: Value, after: Value) -> Value {
    request(VERSION_PATH, before, after, &PACKAGE_CHECKS)
}

fn decide(request: &Value) -> Value {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_vug"))
        .args(["record", "decide-merge", "--input", "file:///dev/stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(cli.stdin.take().unwrap(), "{request}").unwrap();
    let output = cli.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_verdict(request: &Value, class: &str, scope: &str, decision: &str) -> Value {
    let report = decide(request);
    assert_eq!(report["ChangeClass"], class);
    assert_eq!(report["Scope"], scope);
    assert_eq!(report["Decision"], decision);
    report
}

#[test]
fn new_version_of_an_approved_package_auto_merges_with_all_checks_passed() {
    assert_verdict(
        &version_request(Value::Null, blob(VERSION)),
        "record_change",
        "passed",
        "auto_merge",
    );
}

#[test]
fn version_deletion_modification_and_new_patch_inputs_require_approval() {
    let mut patched = blob(VERSION);
    patched["evaluated"]["patches"] = json!([{"file": "fix.patch", "sha256": "b".repeat(64)}]);
    for (before, after, codes) in [
        (
            blob(VERSION),
            blob(&VERSION.replace("example.org", "mirror.example.org")),
            vec!["existing_source_changed", "existing_version_changed"],
        ),
        (blob(VERSION), Value::Null, vec!["version_deleted"]),
        (
            blob(VERSION),
            blob(&VERSION.replace("0123", "abcd")),
            vec!["existing_version_changed"],
        ),
        (Value::Null, patched, vec!["patches_changed"]),
    ] {
        let report = assert_verdict(
            &version_request(before, after),
            "approval_change",
            "requires_approval",
            "requires_approval",
        );
        assert_eq!(
            report["Reasons"],
            json!(
                codes
                    .iter()
                    .map(|code| json!({"Code": code, "Path": VERSION_PATH}))
                    .collect::<Vec<_>>()
            )
        );
    }
}

#[test]
fn package_metadata_addition_modification_and_deletion_require_approval() {
    for (before, after) in [
        (Value::Null, blob(PACKAGE)),
        (
            blob(PACKAGE),
            blob(&PACKAGE.replace("GPL-3.0-or-later", "MIT")),
        ),
        (blob(PACKAGE), Value::Null),
    ] {
        let report = assert_verdict(
            &request(PACKAGE_PATH, before, after, &PACKAGE_CHECKS),
            "approval_change",
            "requires_approval",
            "requires_approval",
        );
        assert_eq!(
            report["Reasons"],
            json!([{"Code": "package_metadata_changed", "Path": PACKAGE_PATH}])
        );
    }
}

#[test]
fn changing_a_recipe_requires_repository_approval() {
    let path = "recipes/hello.nix";
    let side = json!({"mode": "100644"});
    let report = assert_verdict(
        &request(path, side.clone(), side, &[(1, ".")]),
        "repository_change",
        "requires_approval",
        "requires_approval",
    );
    assert_eq!(
        report["Reasons"],
        json!([{"Code": "outside_packages", "Path": path}])
    );
}

#[test]
fn classifies_repository_changes_and_rejects_unsupported_modes() {
    let mut request = request(
        "packages-extra/file",
        Value::Null,
        json!({"mode": "100644"}),
        &[(1, ".")],
    );
    assert_verdict(
        &request,
        "repository_change",
        "requires_approval",
        "requires_approval",
    );

    request["changes"][0]["after"]["mode"] = json!("120000");
    let report = assert_verdict(&request, "repository_change", "failed", "reject");
    assert!(
        report["Reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason["Code"] == "unsupported_git_mode")
    );
}

#[test]
fn reports_missing_targets_and_incomplete_results() {
    let mut request = version_request(Value::Null, blob(VERSION));
    request["required_checks"].as_array_mut().unwrap().pop();
    request["results"].as_array_mut().unwrap().pop();
    request["results"][0]["status"] = json!("incomplete");
    request["results"].as_array_mut().unwrap().remove(1);

    let report = assert_verdict(&request, "record_change", "passed", "incomplete");
    assert_eq!(
        report["IncompleteChecks"],
        json!([
            {"Check": 1, "Target": "hello"},
            {"Check": 3, "Target": "hello"},
            {"Check": 8, "Target": "hello"},
        ])
    );
}

#[test]
fn rejects_failed_duplicate_unexpected_and_stale_results() {
    for (field, value, reason) in [
        ("status", json!("failed"), "check_failed"),
        ("target", json!("wrong"), "unexpected_result"),
        ("check", json!(3), "duplicate_result"),
        (
            "identity",
            json!({
                "base_sha": "5".repeat(40),
                "head_sha": "2".repeat(40),
                "tree_oid": "3".repeat(40),
                "policy_digest": "4".repeat(64),
            }),
            "result_identity_mismatch",
        ),
    ] {
        let mut request = version_request(Value::Null, blob(VERSION));
        request["results"][0][field] = value;
        let report = assert_verdict(&request, "record_change", "passed", "reject");
        assert!(
            report["Reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["Code"] == reason)
        );
        request["results"].as_array_mut().unwrap().reverse();
        assert_eq!(report, decide(&request));
    }
}

#[test]
fn requires_approval_for_unapproved_patch_provenance() {
    let mut request = version_request(Value::Null, blob(VERSION));
    request["results"][3]["status"] = json!("requires_approval");
    assert_verdict(&request, "approval_change", "passed", "requires_approval");
}
