use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use vug::{
    declaration::Declaration,
    starlark::{Context, Evaluation},
};

const ENTRY: &str = r#"
load("./common.star", "profile", "nixpkgs")

def configure(ctx):
    if ctx.host not in ["host-a", "host-b"]:
        fail("unexpected fixture host")
    return {"schema_version": 1, "profile": profile("host-a", ctx.user, ctx.system), "nixpkgs": nixpkgs}
"#;

const COMMON: &str = r#"
def profile(host, user, system):
    return {"id": "fixture", "kind": "home", "host": host, "user": user, "system": system, "store_backend": "nix-daemon"}

nixpkgs = {"rev": "0000000000000000000000000000000000000000", "allow_unfree": False, "permitted_insecure": []}
"#;

fn ctx(host: &str) -> Context {
    Context {
        host: host.into(),
        user: "fixture".into(),
        system: "x86_64-linux".into(),
    }
}

fn worker(dir: &Path, ctx: &Context) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vug"))
        .arg("__evaluate-starlark")
        .args(["declaration", "vug.star", &ctx.host, &ctx.user, &ctx.system])
        .current_dir(dir)
        .env_clear()
        .output()
        .unwrap()
}

fn fixture(dir: &Path) {
    fs::create_dir(dir).unwrap();
    fs::write(dir.join("vug.star"), ENTRY).unwrap();
    fs::write(dir.join("common.star"), COMMON).unwrap();
}

fn evaluated(dir: &Path, ctx: &Context) -> (Declaration, Evaluation) {
    let output = worker(dir, ctx);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let evaluated: Evaluation = serde_json::from_slice(&output.stdout).unwrap();
    (
        Declaration::parse(evaluated.value.clone()).unwrap(),
        evaluated,
    )
}

#[test]
fn same_declaration_and_modules_match_across_host_contexts() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("host-a");
    let second = root.path().join("host-b");
    fixture(&first);
    fixture(&second);
    let (a, ae) = evaluated(&first, &ctx("host-a"));
    let (b, be) = evaluated(&second, &ctx("host-b"));
    assert_eq!(a.digest().unwrap(), b.digest().unwrap());
    assert_eq!(ae.modules, be.modules);
    assert!(ae.modules.contains_key(Path::new("common.star")));
}

#[test]
fn changing_the_declared_host_changes_the_digest() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("fixture");
    fixture(&dir);
    let context = ctx("host-a");
    let (original, _) = evaluated(&dir, &context);
    fs::write(
        dir.join("vug.star"),
        ENTRY.replace("profile(\"host-a\"", "profile(\"host-b\""),
    )
    .unwrap();
    let (changed, _) = evaluated(&dir, &context);
    assert_ne!(original.digest().unwrap(), changed.digest().unwrap());
}

#[test]
fn different_host_cannot_apply_the_declaration() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("fixture");
    fixture(&dir);
    let (declaration, _) = evaluated(&dir, &ctx("host-b"));
    assert!(declaration.check_target(&ctx("host-a")).is_ok());
    assert!(declaration.check_target(&ctx("host-b")).is_err());
}

#[test]
fn escaping_load_and_excessive_evaluation_return_254() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("fixture");
    fixture(&dir);
    fs::write(root.path().join("outside.star"), "value = {}").unwrap();
    fs::write(
        dir.join("vug.star"),
        "load('../outside.star', 'value')\ndef configure(ctx): return value\n",
    )
    .unwrap();
    assert_eq!(worker(&dir, &ctx("host-a")).status.code(), Some(254));
    fs::write(dir.join("vug.star"), "def configure(ctx):\n  x = 0\n  for n in range(1000000):\n    x += n\n  return {'sum': x}\n").unwrap();
    assert_eq!(worker(&dir, &ctx("host-a")).status.code(), Some(254));
}

#[test]
fn registry_allows_shared_modules_but_rejects_other_package_loads() {
    let root = tempfile::tempdir().unwrap();
    let hello = root.path().join("packages/he/hello");
    fs::create_dir_all(hello.join("versions")).unwrap();
    fs::create_dir(root.path().join("lib")).unwrap();
    fs::write(
        root.path().join("lib/license.star"),
        "license = 'GPL-3.0-or-later'\n",
    )
    .unwrap();
    let package = hello.join("package.star");
    fs::write(
        &package,
        r#"
load("//lib/license.star", "license")
PACKAGE = {"schema_version": 1, "name": "hello", "license": license,
           "visibility": "public", "reason": "fast-lane", "recipe": "nix-package",
           "nix_system": "x86_64-linux", "nix_attribute": ["hello"], "outputs": ["out"],
           "upstream": {"sources": ["https://example.org/hello/"]}}
"#,
    )
    .unwrap();
    fs::write(
        hello.join("versions/1.star"),
        r#"
RECORD = {"schema_version": 1, "version": "1",
    "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
    "source": {"url": "https://example.org/hello/1.tar.gz",
               "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
"#,
    )
    .unwrap();
    let check = || {
        Command::new(env!("CARGO_BIN_EXE_vug"))
            .current_dir(root.path())
            .args(["record", "check-tree", "--root", ".", "--evaluated"])
            .output()
            .unwrap()
    };
    let valid = check();
    assert_eq!(valid.status.code(), Some(0), "{:?}", valid);
    let report: serde_json::Value = serde_json::from_slice(&valid.stdout).unwrap();
    assert_eq!(
        report["Records"]["packages/he/hello/package.star"]["license"],
        "GPL-3.0-or-later"
    );
    let other = root.path().join("packages/he/helper");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("private.star"), "license = 'GPL-3.0-or-later'\n").unwrap();
    let text = fs::read_to_string(&package)
        .unwrap()
        .replace("//lib/license.star", "../helper/private.star");
    fs::write(package, text).unwrap();
    let invalid = check();
    assert_eq!(invalid.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&invalid.stdout).contains("forbidden Starlark load"));
}
