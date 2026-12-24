#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use base64::prelude::{BASE64_STANDARD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vug::{
    declaration::Declaration,
    starlark::{Context, digest},
};

const OBJECT: &str = "11111111111111111111111111111111-vug-fixture-runtime";
const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
const HEX: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

struct Fixture {
    root: tempfile::TempDir,
    key: SigningKey,
    ctx: Context,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[73; 32]);
        let mut hostname = [0; 256];
        assert_eq!(
            unsafe { libc::gethostname(hostname.as_mut_ptr(), hostname.len()) },
            0
        );
        let host = unsafe { std::ffi::CStr::from_ptr(hostname.as_ptr()) }
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned();
        let ctx = Context {
            host,
            user,
            system: "x86_64-linux".into(),
        };
        for dir in ["home/.config/vug", "bin", "store/vug/nix-store"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        fs::set_permissions(
            root.path().join("store/vug/nix-store"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::create_dir(root.path().join("store/vug/nix-store").join(OBJECT)).unwrap();
        fs::set_permissions(
            root.path().join("store/vug/nix-store").join(OBJECT),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        let public = BASE64_STANDARD.encode(key.verifying_key().to_bytes());
        fs::write(
            root.path().join("home/.config/vug/trust.toml"),
            format!(
                r#"
schema_version = 1
[lock_keys]
fixture-lock = "{public}"
[substituters."https://fixture.invalid"]
profiles = ["fixture"]
[substituters."https://fixture.invalid".keys]
fixture-cache = "{public}"
"#
            ),
        )
        .unwrap();
        let stub = root.path().join("bin/systemctl");
        fs::write(
            &stub,
            "#!/bin/sh\nprintf 'LoadState=loaded\\nActiveState=active\\n'\n",
        )
        .unwrap();
        fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
        let fixture = Self { root, key, ctx };
        fixture.write_declaration(&fixture.ctx.host);
        fixture.write_lock("https://fixture.invalid");
        fixture
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn with_unit() -> Self {
        let fixture = Self::new();
        fs::create_dir_all(fixture.path("home/.config/systemd/user")).unwrap();
        fixture.unit("vug-demo.service", "one", "restart", false);
        fs::write(
            fixture.path("bin/systemctl"),
            r#"#!/bin/sh
root="$HOME/.."
for name do :; done
case "$name" in
  vug-demo.service) invocation="$root/invocation" ;;
  vug-second.service) invocation="$root/second-invocation" ;;
  *) invocation="$root/invocation-$name" ;;
esac
printf '%s\n' "$*" >> "$root/systemctl.log"
case " $* " in
  *UnitPath*) printf '%s\n' "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"; exit 0 ;;
  *daemon-reload*) exit 0 ;;
  *--job-mode=fail*)
    case "$(cat "$root/job-mode" 2>/dev/null):$name" in
      second-fails:vug-second.service) exit 1 ;;
      second-unknown:vug-second.service) printf 'other' > "$invocation"; exit 1 ;;
    esac
    case "$(cat "$root/job-mode" 2>/dev/null)" in
      fail) exit 1 ;;
      unknown) printf 'other' > "$invocation"; exit 1 ;;
    esac
    case " $* " in
      *" stop "*) rm -f "$invocation" ;;
      *" reload "*) ;;
      *) printf '%s' "$$" > "$invocation" ;;
    esac
    exit 0 ;;
  *vug-apply-*) printf 'LoadState=loaded\nActiveState=active\n'; exit 0 ;;
  *unrelated.timer*)
    printf 'LoadState=loaded\nActiveState=active\nInvocationID=%s\n' "$(cat "$root/timer-invocation")"
    exit 0 ;;
  *app.slice*)
    printf 'LoadState=loaded\nActiveState=active\nFragmentPath=%s\n' "$(cat "$root/slice-fragment")"
    if [ -f "$root/worker-running" ]; then
      printf 'RequiredBy=vug-demo.service vug-apply-00000000-0000-4000-8000-000000000001.service\n'
    else
      printf 'RequiredBy=vug-demo.service\n'
    fi
    exit 0 ;;
esac
link="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$name"
if [ -L "$link" ]; then
  printf 'LoadState=loaded\nFragmentPath=%s\nNames=%s\nCanReload=yes\n' "$link" "$name"
else
  printf 'LoadState=not-found\n'
fi
if [ "$name" = vug-demo.service ] && [ -f "$root/slice-fragment" ]; then
  printf 'Requires=app.slice\n'
fi
if [ "${name#vug-credentials-}" != "$name" ]; then
  printf 'ActiveState=inactive\n'
elif [ -f "$invocation" ]; then
  printf 'ActiveState=active\nInvocationID=%s\n' "$(cat "$invocation")"
else
  printf 'ActiveState=inactive\n'
fi
"#,
        )
        .unwrap();
        fixture
    }

    fn unit(&self, name: &str, arg: &str, policy: &str, protected: bool) {
        self.write_declaration(&self.ctx.host);
        let path = self.path("vug.star");
        let text = fs::read_to_string(&path).unwrap();
        let extra = format!(
            r#"
        "packages": {{"demo": {{"attr": ["hello"], "outputs": ["out"]}}}},
        "units": {{"{name}": {{"owner": "vug", "package": "demo", "output": "out",
            "executable": "bin/hello", "args": ["{arg}"], "restart_policy": "{policy}",
            "protected": {}, "reload_executable": "bin/reload"}}}},
"#,
            if protected { "True" } else { "False" }
        );
        fs::write(path, text.replace("    }\n", &format!("{extra}    }}\n"))).unwrap();
        self.write_lock("https://fixture.invalid");
    }

    fn two_units(&self, arg: &str) {
        self.unit("vug-demo.service", arg, "restart", false);
        let path = self.path("vug.star");
        let text = fs::read_to_string(&path).unwrap();
        let (before, units) = text.split_once("\"units\": {").unwrap();
        let (first, after) = units.split_once("}},\n").unwrap();
        let second = first.replace("vug-demo.service", "vug-second.service");
        fs::write(
            path,
            format!("{before}\"units\": {{{first}}}, {second}}}}},\n{after}"),
        )
        .unwrap();
        self.write_lock("https://fixture.invalid");
    }

    fn cmd(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let path = std::env::join_paths(
            std::iter::once(self.path("bin")).chain(
                std::env::var_os("PATH")
                    .as_deref()
                    .into_iter()
                    .flat_map(std::env::split_paths),
            ),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vug"));
        command
            .current_dir(self.root.path())
            .args(args)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_DATA_HOME", self.path("store"))
            .env("PATH", path);
        command
    }

    fn write_declaration(&self, host: &str) {
        let user = &self.ctx.user;
        fs::write(self.path("vug.star"), format!(r#"
def configure(ctx):
    return {{
        "schema_version": 1,
        "profile": {{"id": "fixture", "kind": "home", "host": "{host}", "user": "{user}", "system": "x86_64-linux", "store_backend": "vug-owned"}},
        "nixpkgs": {{"rev": "{REVISION}", "allow_unfree": False, "permitted_insecure": []}},
        "dotfiles": {{"demo": {{"owner": "vug", "source": "demo.txt"}}}},
    }}
"#)).unwrap();
        fs::write(self.path("demo.txt"), "version 1\n").unwrap();
    }

    fn write_lock(&self, origin: &str) {
        self.write_lock_with_sops(origin, false);
    }

    fn write_lock_with_sops(&self, origin: &str, sops: bool) {
        let raw = vug::starlark::declaration(&self.path("vug.star"), &self.ctx)
            .unwrap()
            .value;
        let declaration = Declaration::parse(raw).unwrap();
        let path = format!("/nix/store/{OBJECT}");
        let nar = fixture_nar(
            self.path("store/vug/nix-store")
                .join(OBJECT)
                .join("bin/hello")
                .exists(),
        );
        let hash = nix32(&nar);
        let nar_size = nar.len();
        let nar_signature = BASE64_STANDARD.encode(
            self.key
                .sign(format!("1;{path};{hash};{nar_size};").as_bytes())
                .to_bytes(),
        );
        let declaration_digest = declaration.digest().unwrap();
        let overlays_digest = digest(&declaration.overlays).unwrap();
        let attributes = if declaration.packages.is_empty() {
            json!({})
        } else {
            json!({"demo":{"attr":["hello"],"outputs":{"out":{"store_path":path}}}})
        };
        let mut lock = json!({
            "schema_version": 1, "declaration_digest": declaration_digest, "lock_key_name": "fixture-lock",
            "eval": {"nixpkgs_rev": REVISION, "system":"x86_64-linux", "allow_unfree":false,"permitted_insecure":[],"overlays_digest":overlays_digest},
            "attributes": attributes, "runtime":{"vug":{"store_path":path,"executable":"bin/vug"}},
            "closure":{(path.as_str()):{"nar_hash":hash,"nar_size":nar_size,"references":[],"substituter_hint":origin,"verified_key_name":"fixture-cache","nar_signature":nar_signature}}
        });
        if sops {
            lock["runtime"]["sops"] = json!({"store_path":path,"executable":"bin/sops"});
        }
        let lock_digest = digest(&lock).unwrap();
        let lock_signature = BASE64_STANDARD.encode(
            self.key
                .sign(format!("vug.lock/v1\n{lock_digest}").as_bytes())
                .to_bytes(),
        );
        let attributes = if declaration.packages.is_empty() {
            String::new()
        } else {
            format!(
                "[attributes.demo]\nattr = [\"hello\"]\n[attributes.demo.outputs.out]\nstore_path = \"{path}\""
            )
        };
        let sops = if sops {
            format!("[runtime.sops]\nstore_path = \"{path}\"\nexecutable = \"bin/sops\"")
        } else {
            String::new()
        };
        fs::write(
            self.path("vug.lock"),
            format!(
                r#"
schema_version = 1
declaration_digest = "{declaration_digest}"
lock_digest = "{lock_digest}"
lock_key_name = "fixture-lock"
lock_signature = "{lock_signature}"
[eval]
nixpkgs_rev = "{REVISION}"
system = "x86_64-linux"
allow_unfree = false
permitted_insecure = []
overlays_digest = "{overlays_digest}"
{attributes}
[runtime.vug]
store_path = "{path}"
executable = "bin/vug"
{sops}
[closure."{path}"]
nar_hash = "{hash}"
nar_size = {nar_size}
references = []
substituter_hint = "{origin}"
verified_key_name = "fixture-cache"
nar_signature = "{nar_signature}"
"#
            ),
        )
        .unwrap();
    }

    fn plan(&self) -> Vec<u8> {
        let output = self.cmd(&["home", "plan"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn perform(&self, plan: &[u8], id: u32) -> (Output, Value) {
        self.perform_with_os(plan, id, None)
    }

    fn perform_with_os(&self, plan: &[u8], id: u32, os: Option<&Value>) -> (Output, Value) {
        let id = format!("00000000-0000-4000-8000-{id:012x}");
        let dir = self.path(&format!("state/vug/operations/{id}"));
        for path in [
            self.path("state/vug"),
            self.path("state/vug/operations"),
            dir.clone(),
        ] {
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(dir.join("plan.json"), plan).unwrap();
        if let Some(os) = os {
            fs::write(dir.join("os.json"), serde_json::to_vec(os).unwrap()).unwrap();
        }
        let output = self.cmd(&["__home-worker", "apply", &id]);
        let result = self.cmd(&["home", "status", "--operation", &id]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        (output, serde_json::from_slice(&result.stdout).unwrap())
    }
}

fn fixture_nar(with_program: bool) -> Vec<u8> {
    let mut words = vec!["nix-archive-1", "(", "type", "directory"];
    if with_program {
        words.extend([
            "entry",
            "(",
            "name",
            "bin",
            "node",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "hello",
            "node",
            "(",
            "type",
            "regular",
            "executable",
            "",
            "contents",
            "hello\n",
            ")",
            ")",
            ")",
            ")",
        ]);
    }
    words.push(")");
    let mut nar = Vec::new();
    for word in words {
        nar.extend_from_slice(&(word.len() as u64).to_le_bytes());
        nar.extend_from_slice(word.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

#[test]
fn credentials_require_a_locked_sops_and_a_private_key_before_switch() {
    let f = Fixture::with_unit();
    let (output, _) = f.perform(&f.plan(), 1);
    assert!(output.status.success(), "{output:?}");
    let path = f.path("vug.star");
    let declaration = fs::read_to_string(&path).unwrap();
    let declaration = declaration
        .replace("\"args\": [\"one\"]", "\"args\": [\"one\"], \"credentials\": [\"payload\"]")
        .replace(
            "        \"units\":",
            "        \"secrets\": {\"payload\": {\"sops_file\": \"fixture.sops.yaml\", \"key\": [\"payload\"]}},\n        \"units\":",
        );
    fs::write(path, declaration).unwrap();
    fs::write(f.path("fixture.sops.yaml"), "payload: ENC[fixture]\n").unwrap();
    f.write_lock("https://fixture.invalid");
    let result = f.cmd(&["home", "plan"]);
    assert_eq!(result.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&result.stderr).contains("fixed sops runtime"));

    f.write_lock_with_sops("https://fixture.invalid", true);
    let (output, status) = f.perform(&f.plan(), 2);
    assert_eq!(output.status.code(), Some(254));
    assert_eq!(status["state"], "aborted");
    assert_eq!(status["active_generation"], 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("sops_age_key_file"));
}

#[test]
fn next_login_preserves_the_old_definition_and_excludes_protected_units() {
    let f = Fixture::with_unit();
    let (output, _) = f.perform(&f.plan(), 1);
    assert!(output.status.success(), "{output:?}");
    let link = f.path("home/.config/systemd/user/vug-demo.service");
    let before = fs::read_link(&link).unwrap();
    f.unit("vug-demo.service", "two", "next-login", false);
    let (output, status) = f.perform(&f.plan(), 2);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(status["active_generation"], 2);
    assert_eq!(fs::read_link(&link).unwrap(), before);
    let manifest = |generation| -> Value {
        serde_json::from_slice(
            &fs::read(f.path(&format!(
                "state/vug/profiles/fixture/generations/{generation}/manifest.json"
            )))
            .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        manifest(2)["deferred_units"]["vug-demo.service"],
        "next-login"
    );
    assert_eq!(
        manifest(2)["pending_login"]["names"],
        json!(["vug-demo.service"])
    );
    assert!(manifest(2)["pending_login"]["enqueued"].is_object());

    f.unit("vug-demo.service", "three", "next-login", true);
    let plan = f.cmd(&["home", "plan", "--allow-protected", "vug-demo.service"]);
    assert!(plan.status.success(), "{plan:?}");
    let (output, status) = f.perform(&plan.stdout, 3);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(status["active_generation"], 3);
    assert_eq!(
        manifest(3)["deferred_units"]["vug-demo.service"],
        "next-login"
    );
    assert!(manifest(3)["pending_login"].is_null());
    assert_eq!(fs::read_link(&link).unwrap(), before);

    f.unit("vug-demo.service", "four", "next-login", false);
    let plan = f.cmd(&["home", "plan"]);
    assert_eq!(plan.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&plan.stderr).contains("protected unit denied"));
}

#[test]
fn rollback_restores_the_retained_unit_set_without_deferring() {
    let f = Fixture::with_unit();
    f.write_declaration(&f.ctx.host);
    f.write_lock("https://fixture.invalid");
    assert!(f.perform(&f.plan(), 1).0.status.success());

    f.unit("vug-demo.service", "one", "restart", false);
    assert!(f.perform(&f.plan(), 2).0.status.success());
    f.unit("vug-demo.service", "one", "next-login", false);
    assert!(f.perform(&f.plan(), 3).0.status.success());
    let plan = f.cmd(&["home", "rollback", "--generation", "1"]);
    assert!(plan.status.success(), "{plan:?}");
    let (output, status) = f.perform(&plan.stdout, 4);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(status["active_generation"], 1);
    assert!(
        !f.path("home/.config/systemd/user/vug-demo.service")
            .is_symlink()
    );
}

fn nix32(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::from("sha256:");
    for i in (0..52).rev() {
        let b = i * 5;
        let byte = b / 8;
        let chunk = u16::from(digest[byte]) | (u16::from(*digest.get(byte + 1).unwrap_or(&0)) << 8);
        output.push(char::from(HEX[((chunk >> (b % 8)) & 31) as usize]));
    }
    output
}

#[test]
fn activation_recheck_and_rollback_keep_signed_local_generations() {
    let f = Fixture::new();
    let plan = f.plan();
    let (output, status) = f.perform(&plan, 1);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(status["state"], "succeeded");
    assert_eq!(status["active_generation"], 1);
    assert_eq!(
        fs::read_to_string(f.path("home/demo")).unwrap(),
        "version 1\n"
    );
    fs::write(f.path("demo.txt"), "version 2\n").unwrap();
    let plan = f.plan();
    let (output, status) = f.perform(&plan, 2);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(status["active_generation"], 2);
    assert_eq!(
        fs::read_to_string(f.path("home/demo")).unwrap(),
        "version 2\n"
    );
    let gc = f.cmd(&[
        "store",
        "gc",
        "--apply",
        "--profile",
        "fixture",
        "--keep",
        "1",
    ]);
    assert_eq!(
        gc.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&gc.stderr)
    );
    let rollback = f.cmd(&["home", "rollback", "--generation", "1"]);
    assert_eq!(
        rollback.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    let (output, status) = f.perform(&rollback.stdout, 3);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(status["active_generation"], 1);
    assert_eq!(
        fs::read_to_string(f.path("home/demo")).unwrap(),
        "version 1\n"
    );
    assert_eq!(
        fs::read_link(f.path("state/vug/profiles/fixture/current")).unwrap(),
        Path::new("generations/1")
    );
}

#[test]
fn home_verify_checks_signed_inputs_without_state_or_store() {
    let f = Fixture::new();
    fs::rename(f.path("vug.lock"), f.path("signed.lock")).unwrap();
    fs::remove_dir_all(f.path("store")).unwrap();
    fs::write(f.path("home/demo.backup"), "not part of lock verification").unwrap();
    let args = ["home", "verify", "--lock", "signed.lock"];
    let output = f.cmd(&args);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["state"], "verified");
    assert_eq!(report["profile"], "fixture");
    assert_eq!(report["store_backend"], "vug-owned");
    assert_eq!(report["lock_key_name"], "fixture-lock");
    assert_eq!(report["packages"], 0);
    assert_eq!(report["runtime_tools"], 1);
    assert_eq!(report["closure_paths"], 1);
    assert_eq!(report["local_build_paths"], 0);
    for field in ["declaration_digest", "lock_digest"] {
        assert_eq!(report[field].as_str().unwrap().len(), 64);
    }
    assert!(!f.path("state").exists());
    assert!(!f.path("store").exists());
    assert!(!f.path("home/demo").exists());
}

#[test]
fn home_verify_reports_invalid_lock_or_trust_input() {
    let f = Fixture::new();
    let lock_path = f.path("vug.lock");
    let trust_path = f.path("home/.config/vug/trust.toml");
    for (file, label) in [
        (&lock_path, "invalid lock TOML"),
        (&trust_path, "invalid trust TOML"),
    ] {
        let original = fs::read(file).unwrap();
        fs::write(file, "schema_version = [").unwrap();
        let output = f.cmd(&["home", "verify"]);
        assert_eq!(output.status.code(), Some(254), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["code"], "INVALID_INPUT");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(label), "{stderr}");
        assert!(
            stderr.contains(file.file_name().unwrap().to_str().unwrap()),
            "{stderr}"
        );
        fs::write(file, original).unwrap();
    }

    let lock = fs::read_to_string(&lock_path).unwrap();
    let original = lock
        .lines()
        .find(|line| line.starts_with("lock_signature = "))
        .unwrap();
    let signature = BASE64_STANDARD.encode([1; 64]);
    fs::write(
        lock_path,
        lock.replace(original, &format!("lock_signature = \"{signature}\"")),
    )
    .unwrap();
    let output = f.cmd(&["home", "verify"]);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid Ed25519 signature"));
    assert!(!f.path("state").exists());
}

#[test]
fn doctor_reports_active_roots_and_detects_missing_pin() {
    let f = Fixture::new();
    let check = || -> Value {
        let output = f.cmd(&["store", "doctor"]);
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    };
    assert_eq!(check()["checks"]["gc_roots"], "unknown");
    assert!(f.perform(&f.plan(), 1).0.status.success());
    assert_eq!(check()["checks"]["gc_roots"], "passed");
    fs::remove_file(f.path("state/vug/profiles/fixture/generations/1/roots/0")).unwrap();
    assert_eq!(check()["checks"]["gc_roots"], "failed");
}

#[test]
fn gc_cannot_prune_a_store_using_another_state_directory() {
    let f = Fixture::new();
    assert!(f.perform(&f.plan(), 1).0.status.success());
    let store = f.path("store/vug/nix-store");
    let owned = store.join(".vug-owned");
    fs::create_dir(&owned).unwrap();
    fs::write(owned.join(OBJECT), "").unwrap();
    let args = [
        "store",
        "gc",
        "--apply",
        "--profile",
        "fixture",
        "--keep",
        "1",
    ];

    let output = f
        .command(&args)
        .env("XDG_STATE_HOME", f.path("other-state"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("belongs to a different state directory")
    );
    assert!(store.join(OBJECT).exists());
    assert!(f.cmd(&args).status.success());
    assert!(store.join(OBJECT).exists());

    let local = f.cmd(&["store", "doctor"]);
    let other = f
        .command(&["store", "doctor"])
        .env("XDG_STATE_HOME", f.path("other-state"))
        .output()
        .unwrap();
    for (output, expected) in [(local, "passed"), (other, "failed")] {
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["checks"]["store"], expected);
    }
}

#[test]
fn file_collision_after_plan_aborts_without_switching() {
    let f = Fixture::new();
    let plan = f.plan();
    fs::write(f.path("home/demo"), "external\n").unwrap();
    let (output, status) = f.perform(&plan, 1);
    assert_eq!(output.status.code(), Some(254));
    assert_eq!(status["state"], "aborted");
    assert!(status["active_generation"].is_null());
    assert_eq!(
        fs::read_to_string(f.path("home/demo")).unwrap(),
        "external\n"
    );
    assert!(!f.path("state/vug/profiles/fixture/current").exists());
}

#[test]
fn edited_generation_content_invalidates_a_saved_plan() {
    let f = Fixture::with_unit();
    assert!(f.perform(&f.plan(), 1).0.status.success());
    let plan = f.plan();
    let generated = fs::read_link(f.path("home/demo")).unwrap();
    assert_eq!(
        fs::metadata(&generated).unwrap().permissions().mode() & 0o777,
        0o444
    );
    fs::set_permissions(&generated, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(generated, "externally edited\n").unwrap();
    let (output, status) = f.perform(&plan, 2);
    assert_eq!(output.status.code(), Some(254), "{:?}", output);
    assert_eq!(status["state"], "aborted");
    assert_eq!(status["code"], "OWNERSHIP_CONFLICT");
    assert_eq!(status["active_generation"], 1);
}

#[test]
fn an_edited_generation_file_conflicts_only_with_changes_to_that_file() {
    let f = Fixture::new();
    fs::write(f.path("other.txt"), "other 1\n").unwrap();
    let path = f.path("vug.star");
    let both = fs::read_to_string(&path).unwrap().replace(
        "\"source\": \"demo.txt\"}",
        "\"source\": \"demo.txt\"}, \"other\": {\"owner\": \"vug\", \"source\": \"other.txt\"}",
    );
    fs::write(&path, &both).unwrap();
    f.write_lock("https://fixture.invalid");
    assert!(f.perform(&f.plan(), 1).0.status.success());

    let edit = |text: &str| {
        let generated = fs::read_link(f.path("home/demo")).unwrap();
        fs::set_permissions(&generated, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(generated, text).unwrap();
    };
    edit("edited\n");

    // The edit is reported, and does not stop the state from being read.
    let status = f.cmd(&["home", "status", "--profile", "fixture"]);
    assert_eq!(status.status.code(), Some(0), "{status:?}");
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["edited_files"], json!(["demo"]));

    fs::write(f.path("other.txt"), "other 2\n").unwrap();
    let refused = f.cmd(&["home", "plan"]);
    assert_eq!(refused.status.code(), Some(254), "{refused:?}");
    let error: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(error["code"], "OWNERSHIP_CONFLICT");
    assert!(error.to_string().contains("demo"), "{error}");

    // Declaring the edited content adopts it.
    fs::write(f.path("demo.txt"), "edited\n").unwrap();
    let (output, _) = f.perform(&f.plan(), 2);
    assert!(output.status.success(), "{output:?}");
    let read = |name: &str| fs::read_to_string(f.path("home").join(name)).unwrap();
    assert_eq!(
        (read("demo"), read("other")),
        ("edited\n".into(), "other 2\n".into())
    );

    // A generation whose file was edited is not a rollback target.
    let rollback = f.cmd(&["home", "rollback", "--generation", "1"]);
    assert_eq!(rollback.status.code(), Some(254), "{rollback:?}");
    let error: Value = serde_json::from_slice(&rollback.stdout).unwrap();
    assert_eq!(error["code"], "OWNERSHIP_CONFLICT");

    // Removing the link gives the edit up.
    edit("edited again\n");
    assert_eq!(f.cmd(&["home", "plan"]).status.code(), Some(254));
    fs::remove_file(f.path("home/demo")).unwrap();
    let (output, _) = f.perform(&f.plan(), 3);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(read("demo"), "edited\n");
}

#[test]
fn environment_commands_report_json_only() {
    let f = Fixture::new();
    fs::remove_dir_all(f.path("store")).unwrap();
    for command in [
        &["plan"][..],
        &["switch"],
        &["home", "plan"],
        &["home", "apply"],
        &["home", "verify"],
        &["home", "status", "--profile", "fixture"],
        &["home", "rollback", "--generation", "1"],
        &["store", "doctor"],
        &["store", "gc", "--profile", "fixture"],
        &["record", "lock"],
    ] {
        for format in ["text", "table"] {
            let output = f.cmd(&[command, &["--output", format]].concat());
            assert_eq!(output.status.code(), Some(252), "{command:?} {output:?}");
            assert!(output.stdout.is_empty(), "{command:?} {output:?}");
        }
    }
    assert!(!f.path("state").exists());
    assert!(!f.path("store").exists());

    // A failure is JSON on stdout and a message on stderr.
    let output = f.cmd(&["home", "plan", "--file", "missing.star"]);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["code"], "INVALID_INPUT");
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing.star"));
}

#[test]
fn units_are_managed_below_the_configuration_directory() {
    let f = Fixture::with_unit();
    let config = f.path("config");
    fs::rename(f.path("home/.config"), &config).unwrap();
    let run = |args: &[&str]| {
        let mut command = f.command(args);
        command.env("XDG_CONFIG_HOME", &config).output().unwrap()
    };
    let plan = run(&["home", "plan"]);
    assert_eq!(plan.status.code(), Some(0), "{plan:?}");
    let id = "00000000-0000-4000-8000-000000000001";
    let dir = f.path("state/vug/operations").join(id);
    fs::create_dir_all(&dir).unwrap();
    for path in ["state/vug", "state/vug/operations"] {
        fs::set_permissions(f.path(path), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("plan.json"), &plan.stdout).unwrap();
    let output = run(&["__home-worker", "apply", id]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        fs::symlink_metadata(config.join("systemd/user/vug-demo.service"))
            .unwrap()
            .is_symlink()
    );
    assert!(!f.path("home/.config").exists());
}

#[test]
fn a_rolled_back_apply_removes_the_directories_it_created() {
    let f = Fixture::with_unit();
    let path = f.path("vug.star");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace("{\"demo\": {\"owner\"", "{\".new/a/demo\": {\"owner\""),
    )
    .unwrap();
    f.write_lock("https://fixture.invalid");
    let plan = f.plan();
    fs::write(f.path("job-mode"), "fail").unwrap();
    let (output, status) = f.perform(&plan, 1);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(status["state"], "rolled_back", "{status}");
    assert!(!f.path("home/.new").exists());
    assert!(f.path("home/.config/systemd/user").exists());
}

#[test]
fn gc_prunes_finished_operations_beyond_the_retained_ones() {
    let f = Fixture::new();
    for n in 1..=4 {
        fs::write(f.path("demo.txt"), format!("version {n}\n")).unwrap();
        assert!(f.perform(&f.plan(), n).0.status.success());
    }
    let ids = || {
        let mut ids: Vec<String> = fs::read_dir(f.path("state/vug/operations"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("00000000-"))
            .collect();
        ids.sort();
        ids
    };
    let gc = |apply: &[&str]| -> Value {
        let args = ["store", "gc", "--profile", "fixture", "--keep", "2"];
        let output = f.cmd(&[&args[..], apply].concat());
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let id = |n: u32| format!("00000000-0000-4000-8000-{n:012x}");
    let expected = json!([id(1), id(2)]);
    assert_eq!(gc(&[])["removed_operations"], expected);
    assert_eq!(ids().len(), 4);
    assert_eq!(gc(&["--apply"])["removed_operations"], expected);
    assert_eq!(ids(), [id(3), id(4)]);
}

#[test]
fn rejects_backup_unregistered_origin_and_wrong_host_at_their_boundaries() {
    let f = Fixture::new();
    fs::write(f.path("home/demo.backup"), "leave intact").unwrap();
    let output = f.cmd(&["home", "plan"]);
    assert_eq!(output.status.code(), Some(254));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["code"],
        "OWNERSHIP_CONFLICT"
    );
    fs::remove_file(f.path("home/demo.backup")).unwrap();
    f.write_lock("https://new-origin.invalid");
    let output = f.cmd(&["home", "plan"]);
    assert_eq!(output.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&output.stderr).contains("substituter is not permitted"));
    f.write_declaration("not-the-fixture-host.invalid");
    f.write_lock("https://fixture.invalid");
    let output = f.cmd(&["home", "plan"]);
    assert_eq!(output.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not match the local host"));
    assert!(!f.path("state").exists());
}

#[test]
fn rejects_home_manager_file_and_modified_lock_signature() {
    let f = Fixture::new();
    std::os::unix::fs::symlink(
        "/nix/store/11111111111111111111111111111111-home-manager-files/demo",
        f.path("home/demo"),
    )
    .unwrap();
    let output = f.cmd(&["home", "plan"]);
    assert_eq!(output.status.code(), Some(254));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["detail"],
        json!({"path":"demo","owner":"home-manager"})
    );
    fs::remove_file(f.path("home/demo")).unwrap();
    let lock_path = f.path("vug.lock");
    let lock = fs::read_to_string(&lock_path).unwrap();
    let line = lock
        .lines()
        .find(|l| l.starts_with("lock_signature = "))
        .unwrap();
    let signature = BASE64_STANDARD.encode([1; 64]);
    fs::write(
        lock_path,
        lock.replace(line, &format!("lock_signature = \"{signature}\"")),
    )
    .unwrap();
    let output = f.cmd(&["home", "plan"]);
    assert_eq!(output.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid Ed25519 signature"));
    assert!(!f.path("state").exists());
}

#[test]
fn managed_unit_activity_is_scoped_and_rechecked() {
    let f = Fixture::with_unit();
    let plan = f.plan();
    fs::write(f.path("timer-invocation"), "unrelated").unwrap();
    let (output, status) = f.perform(&plan, 1);
    assert_eq!(output.status.code(), Some(0), "{:?}", output);
    assert_eq!(status["state"], "succeeded");
    let definition =
        fs::read_to_string(f.path("home/.config/systemd/user/vug-demo.service")).unwrap();
    assert!(
        !fs::read_to_string(f.path("systemctl.log"))
            .unwrap()
            .contains("unrelated.timer")
    );
    assert!(definition.contains(&format!("/nix/store/{OBJECT}/bin/hello")));
    assert!(!definition.contains("/bin/readlink"));
    assert!(!definition.contains("/bin/vug"));
    f.unit("vug-demo.service", "two", "restart", false);
    let plan = f.plan();
    fs::write(f.path("invocation"), "externally-restarted").unwrap();
    let (output, status) = f.perform(&plan, 2);
    assert_eq!(output.status.code(), Some(254), "{:?}", output);
    assert_eq!(status["state"], "aborted");
    assert_eq!(status["active_generation"], 1);
    assert_eq!(
        fs::read_to_string(f.path("home/.config/systemd/user/vug-demo.service")).unwrap(),
        definition
    );
}

#[test]
fn transient_worker_on_shared_dependency_does_not_invalidate_plan() {
    let f = Fixture::with_unit();
    fs::write(f.path("slice-fragment"), "/etc/systemd/user/app.slice").unwrap();
    let plan = f.plan();
    fs::write(f.path("worker-running"), "").unwrap();
    let (output, status) = f.perform(&plan, 1);
    assert_eq!(output.status.code(), Some(0), "{:?}", output);
    assert_eq!(status["state"], "succeeded");

    f.unit("vug-demo.service", "two", "restart", false);
    let plan = f.plan();
    fs::write(f.path("slice-fragment"), "/run/systemd/user/app.slice").unwrap();
    let (output, status) = f.perform(&plan, 2);
    assert_eq!(output.status.code(), Some(254), "{:?}", output);
    assert_eq!(status["code"], "PRECONDITIONS_CHANGED");
    assert_eq!(status["active_generation"], 1);
}

#[test]
fn failed_restart_restores_definitions_but_unknown_jobs_require_recovery() {
    for (mode, expected) in [("fail", "rolled_back"), ("unknown", "needs_recovery")] {
        let f = Fixture::with_unit();
        let (initial, _) = f.perform(&f.plan(), 1);
        assert_eq!(initial.status.code(), Some(0), "{:?}", initial);
        let unit = f.path("home/.config/systemd/user/vug-demo.service");
        let original = fs::read_link(&unit).unwrap();
        f.unit("vug-demo.service", "two", "restart", false);
        fs::write(f.path("demo.txt"), "version 2\n").unwrap();
        fs::write(f.path("job-mode"), mode).unwrap();
        let (output, status) = f.perform(&f.plan(), 2);
        assert_eq!(output.status.code(), Some(255), "{:?}", output);
        assert_eq!(status["state"], expected);
        assert_eq!(status["active_generation"], 1);
        assert_eq!(fs::read_link(&unit).unwrap(), original);
        assert_eq!(
            fs::read_to_string(f.path("home/demo")).unwrap(),
            "version 1\n"
        );
        let journal = fs::read_to_string(
            f.path("state/vug/operations/00000000-0000-4000-8000-000000000002/events.jsonl"),
        )
        .unwrap();
        assert!(journal.contains("\"target\":\"job:vug-demo.service\""));
        assert!(journal.contains("\"phase\":\"recovering\""));
    }
}

#[test]
fn partial_apply_restarts_the_restored_definition_and_does_not_repeat_the_recovery_job() {
    for (mode, expected) in [
        ("second-fails", "rolled_back"),
        ("second-unknown", "needs_recovery"),
    ] {
        let f = Fixture::with_unit();
        f.two_units("one");
        let (initial, _) = f.perform(&f.plan(), 1);
        assert_eq!(initial.status.code(), Some(0), "{initial:?}");
        let original_second = fs::read(f.path("second-invocation")).unwrap();
        let unit = f.path("home/.config/systemd/user/vug-demo.service");
        let before = fs::read_link(&unit).unwrap();
        fs::write(f.path("systemctl.log"), "").unwrap();
        f.two_units("two");
        fs::write(f.path("job-mode"), mode).unwrap();
        let (output, status) = f.perform(&f.plan(), 2);
        assert_eq!(output.status.code(), Some(255), "{output:?}");
        assert_eq!(status["state"], expected);
        assert_eq!(status["active_generation"], 1);
        assert_eq!(fs::read_link(&unit).unwrap(), before);
        let restarts = || {
            fs::read_to_string(f.path("systemctl.log"))
                .unwrap()
                .matches("--job-mode=fail restart -- vug-demo.service")
                .count()
        };
        assert_eq!(restarts(), 2);
        if expected == "needs_recovery" {
            fs::write(f.path("second-invocation"), original_second).unwrap();
            let id = "00000000-0000-4000-8000-000000000002";
            f.cmd(&["__home-worker", "recover", id]);
            let output = f.cmd(&["home", "status", "--operation", id]);
            let status: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(status["state"], "rolled_back");
            assert_eq!(restarts(), 2);
        }
    }
}

#[test]
fn protects_managed_units_and_defers_manual_changes() {
    let f = Fixture::with_unit();
    f.unit("vug-protected.service", "one", "restart", true);
    let denied = f.cmd(&["home", "plan"]);
    assert_eq!(denied.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("protected unit denied"));
    f.unit("vug-demo.service", "one", "restart", false);
    let (output, _) = f.perform(&f.plan(), 1);
    assert_eq!(output.status.code(), Some(0), "{:?}", output);
    let unit = f.path("home/.config/systemd/user/vug-demo.service");
    let original = fs::read_link(&unit).unwrap();
    f.unit("vug-demo.service", "two", "manual", false);
    let (output, status) = f.perform(&f.plan(), 2);
    assert_eq!(output.status.code(), Some(0), "{:?}", output);
    assert_eq!(status["units"][0]["action"], "deferred");
    assert_eq!(fs::read_link(&unit).unwrap(), original);
}

#[test]
fn protection_cannot_be_cleared_without_an_override() {
    let f = Fixture::with_unit();
    f.unit("vug-demo.service", "one", "restart", true);
    let plan = f.cmd(&["home", "plan", "--allow-protected", "vug-demo.service"]);
    assert!(plan.status.success(), "{:?}", plan);
    assert!(f.perform(&plan.stdout, 1).0.status.success());
    f.unit("vug-demo.service", "one", "restart", false);
    let denied = f.cmd(&["home", "plan"]);
    assert_eq!(denied.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("protected unit denied"));
}

#[test]
fn reload_keeps_the_start_command_and_does_not_fall_back_to_restart() {
    let f = Fixture::with_unit();
    let (initial, _) = f.perform(&f.plan(), 1);
    assert_eq!(initial.status.code(), Some(0), "{:?}", initial);
    f.unit("vug-demo.service", "one", "reload", false);
    let path = f.path("vug.star");
    let declaration = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        declaration.replace(
            "\"reload_executable\": \"bin/reload\"",
            "\"reload_executable\": \"bin/reload\", \"reload_args\": [\"refresh\"]",
        ),
    )
    .unwrap();
    f.write_lock("https://fixture.invalid");
    let plan = f.plan();
    let target: Value = serde_json::from_slice(&plan).unwrap();
    assert_eq!(target["fixed"]["units"][0]["action"], "reload");
    fs::write(f.path("job-mode"), "fail").unwrap();
    let (output, status) = f.perform(&plan, 2);
    assert_eq!(output.status.code(), Some(255), "{:?}", output);
    assert_eq!(status["state"], "rolled_back");
    let log = fs::read_to_string(f.path("systemctl.log")).unwrap();
    assert!(log.contains("--job-mode=fail reload -- vug-demo.service"));
    assert!(!log.contains("--job-mode=fail restart"));
}

#[test]
fn record_lock_rejects_a_custom_recipe_outside_the_pinned_registry_digest() {
    let f = Fixture::new();
    let registry = f.path("registry");
    let paths = [
        (".gitignore", "recipes/\n"),
        (
            "packages/de/demo/package.star",
            r#"PACKAGE = {
    "schema_version": 1, "name": "demo", "license": "MIT",
    "visibility": "public", "reason": "missing", "recipe": "recipes/demo.nix",
    "nix_system": "x86_64-linux", "nix_attribute": ["demo"], "outputs": ["out"],
    "upstream": {"sources": ["https://example.org/demo/"]},
}
"#,
        ),
        (
            "packages/de/demo/versions/1.star",
            r#"RECORD = {
    "schema_version": 1, "version": "1",
    "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
    "source": {"url": "https://example.org/demo/1.tar.gz",
               "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
}
"#,
        ),
    ];
    let mut hashes = std::collections::BTreeMap::new();
    for (path, content) in paths {
        let full = registry.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
        hashes.insert(path, vug::starlark::sha256(content.as_bytes()));
    }
    fs::create_dir(registry.join("recipes")).unwrap();
    fs::write(
        registry.join("recipes/demo.nix"),
        "{ pkgs, prev, patches, src, version }: prev",
    )
    .unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&registry)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "Fixture", "--no-gpg-sign"]);
    let registry_rev = git(&["rev-parse", "HEAD"]);
    let registry_digest = digest(&hashes).unwrap();
    let declaration = f.path("vug.star");
    let text = fs::read_to_string(&declaration).unwrap();
    let overlay = format!(
        r#"        "overlays": [{{"id": "exceptions", "visibility": "public", "registry_rev": "{registry_rev}", "digest": "{registry_digest}"}}],
        "packages": {{"demo": {{"attr": ["demo"], "outputs": ["out"], "overlay": "exceptions", "record": "demo", "version": "1"}}}},
"#
    );
    fs::write(
        &declaration,
        text.replace("    }\n", &format!("{overlay}    }}\n")),
    )
    .unwrap();
    let mut key = f.key.to_bytes().to_vec();
    key.extend_from_slice(f.key.verifying_key().as_bytes());
    let secret = f.path("signing-key");
    fs::write(
        &secret,
        format!("fixture-lock:{}\n", BASE64_STANDARD.encode(key)),
    )
    .unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let output = f.cmd(&[
        "record",
        "lock",
        "--signing-key",
        "signing-key",
        "--registry",
        "exceptions=registry",
    ]);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("recipe for demo is not pinned by the registry digest")
    );
}

#[test]
fn structured_and_text_dotfiles_are_staged_and_restored() {
    let f = Fixture::new();
    let path = f.path("vug.star");
    let declaration = fs::read_to_string(&path).unwrap().replace("    }\n", r##"
        "dotfiles": {
            "settings.json": {"owner": "vug", "format": "json", "data": {"z": None, "a": [True, 2.5, "one\ntwo"]}},
            "settings.toml": {"owner": "vug", "format": "toml", "data": {"table": {"z": "value", "a": 1}}},
            "settings.yaml": {"owner": "vug", "format": "yaml", "data": {"z": None, "a": ["yes", "# line", 2.0]}},
            "settings.ini": {"owner": "vug", "format": "ini", "data": {"z": {"b": 2, "a": True}, "a": "top"}},
            "demo": {"owner": "vug", "text": "#!/bin/sh\n exit 42\n"},
        },
        "warnings": ["deprecated fixture option"],
    }
"##);
    // Replace the original declaration's dotfiles entry in the test fixture.
    let declaration = declaration
        .lines()
        .filter(|line| !line.contains("\"source\": \"demo.txt\""))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, &declaration).unwrap();
    f.write_lock("https://fixture.invalid");
    let plan = f.cmd(&["plan"]);
    assert!(plan.status.success(), "{plan:?}");
    let value: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(value["warnings"], json!(["deprecated fixture option"]));
    assert_eq!(
        value["fixed"]["acquisition"][format!("/nix/store/{OBJECT}")]["acquisition"],
        "local_present"
    );
    let (output, _) = f.perform(&plan.stdout, 1);
    assert!(output.status.success(), "{output:?}");
    let read = |name: &str| fs::read_to_string(f.path("home").join(name)).unwrap();
    assert_eq!(
        read("settings.json"),
        "{\n  \"a\": [\n    true,\n    2.5,\n    \"one\\ntwo\"\n  ],\n  \"z\": null\n}\n"
    );
    let toml: toml::Value = toml::from_str(&read("settings.toml")).unwrap();
    assert_eq!(
        toml["table"]["a"].as_integer(),
        Some(1),
        "{:?}",
        read("settings.toml")
    );
    assert!(read("settings.yaml").contains("\"yes\""));
    assert!(read("settings.yaml").contains("\"z\": null"));
    assert_eq!(read("settings.ini"), "a=top\n\n[z]\na=true\nb=2\n");
    assert_eq!(read("demo"), "#!/bin/sh\n exit 42\n");
    assert_eq!(
        fs::metadata(f.path("home/demo"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );

    f.write_declaration(&f.ctx.host);
    f.write_lock("https://fixture.invalid");
    assert!(f.perform(&f.plan(), 2).0.status.success());
    assert!(!f.path("home/settings.json").exists());
    let rollback = f.cmd(&["home", "rollback", "--generation", "1"]);
    assert!(rollback.status.success(), "{rollback:?}");
    assert!(f.perform(&rollback.stdout, 3).0.status.success());
    assert_eq!(read("demo"), "#!/bin/sh\n exit 42\n");
    assert_eq!(
        fs::read_link(f.path("state/vug/current")).unwrap(),
        Path::new("profiles/fixture/current")
    );
}

#[test]
fn timers_signal_reload_and_desktop_entry_follow_the_active_generation() {
    let f = Fixture::with_unit();
    assert!(f.perform(&f.plan(), 1).0.status.success());
    f.unit("vug-demo.service", "one", "reload", false);
    let path = f.path("vug.star");
    let declaration = fs::read_to_string(&path).unwrap()
        .replace("\"reload_executable\": \"bin/reload\"", "\"reload_signal\": \"USR1\"")
        .replace("    }\n", r#"
        "timers": {"vug-demo.timer": {"owner": "vug", "unit": "vug-demo.service", "on_calendar": "daily"}},
        "desktop_entries": {"org.example.Demo": {"owner": "vug", "name": " Demo program", "package": "demo",
            "executable": "hello", "args": ["$literal", "100%", "two words"], "categories": ["Utility"]}},
    }
"#);
    fs::write(&path, &declaration).unwrap();
    let store = f.path("store/vug/nix-store").join(OBJECT);
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(store.join("bin")).unwrap();
    fs::write(store.join("bin/hello"), "hello\n").unwrap();
    for file in [store.join("bin/hello"), store.join("bin"), store] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o555)).unwrap();
    }
    f.write_lock("https://fixture.invalid");
    let (output, _) = f.perform(&f.plan(), 2);
    assert!(output.status.success(), "{output:?}");
    let service = fs::read_to_string(f.path("home/.config/systemd/user/vug-demo.service")).unwrap();
    assert!(service.contains(&format!(
        "ExecReload=\"/nix/store/{OBJECT}/bin/vug\" \"internal\" \"signal\" \"--signal\" \"USR1\" \
         \"--unit\" \"vug-demo.service\" \"--pid\" \"${{MAINPID}}\"\n"
    )));
    assert!(!service.contains("ExecReload=:"));
    let timers = f.path("home/.config/systemd/user");
    let timer = fs::read_to_string(timers.join("vug-demo.timer")).unwrap();
    assert!(timer.contains("Unit=vug-demo.service\n"));
    assert!(timer.contains("OnCalendar=daily\n"));
    assert_eq!(
        fs::read_link(timers.join("timers.target.wants/vug-demo.timer")).unwrap(),
        Path::new("../vug-demo.timer")
    );
    let desktop_path = f.path("home/.local/share/applications/org.example.Demo.desktop");
    let content = fs::read_to_string(&desktop_path).unwrap();
    assert!(content.contains(&format!(
        "Exec=\"{}/current/bin/hello\" ",
        f.path("state/vug").display()
    )));
    assert!(content.contains(r#""\\$literal" "100%%" "two words""#));
    assert!(content.contains("Categories=Utility;"));
    assert!(content.contains("\nName=\\sDemo program\n"), "{content}");
    assert_eq!(
        fs::metadata(desktop_path).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(
        fs::read_link(f.path("state/vug/current/bin/hello")).unwrap(),
        Path::new(&format!("/nix/store/{OBJECT}/bin/hello"))
    );

    fs::write(&path, declaration.replace("\"daily\"", "\"hourly\"")).unwrap();
    f.write_lock("https://fixture.invalid");
    assert!(f.perform(&f.plan(), 3).0.status.success());
    fs::write(
        &path,
        declaration.replace(
            "\"on_calendar\": \"daily\"",
            "\"on_calendar\": \"daily\", \"enabled\": False",
        ),
    )
    .unwrap();
    f.write_lock("https://fixture.invalid");
    assert!(f.perform(&f.plan(), 4).0.status.success());
    assert!(fs::symlink_metadata(timers.join("timers.target.wants/vug-demo.timer")).is_err());
    let log = fs::read_to_string(f.path("systemctl.log")).unwrap();
    for job in ["start", "restart", "stop"] {
        assert!(log.contains(&format!("--job-mode=fail {job} -- vug-demo.timer")));
    }
    assert!(log.contains("--job-mode=fail reload -- vug-demo.service"));
    assert!(!log.contains("restart timers.target"));
}

#[test]
fn switch_dry_run_has_an_unchanged_os_and_home_failure_can_retain_switched_os() {
    let f = Fixture::new();
    fs::write(
        f.path("bin/sudo"),
        "#!/bin/sh\ntouch \"$HOME/sudo-called\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(f.path("bin/sudo"), fs::Permissions::from_mode(0o755)).unwrap();
    let dry = f.cmd(&["switch", "--dry-run"]);
    assert!(dry.status.success(), "{dry:?}");
    let report: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["os"]["status"], "unchanged");
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["home"]["kind"], "apply");
    assert!(!f.path("home/sudo-called").exists());
    assert!(!f.path("state/vug").exists());

    let plan = f.plan();
    fs::write(f.path("home/demo"), "foreign").unwrap();
    let os = json!({"status":"switched", "exit_code": 0});
    let (output, status) = f.perform_with_os(&plan, 2, Some(&os));
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    assert_eq!(status["state"], "aborted");
    assert_eq!(status["os"], os);
}

#[test]
fn plan_and_switch_reject_invalid_os_candidate_paths() {
    let f = Fixture::new();
    for command in ["plan", "switch"] {
        let result = f.cmd(&[command, "--file", "missing.star", "--os-candidate", "help"]);
        assert_eq!(result.status.code(), Some(254), "{result:?}");
        let error: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(error["code"], "INVALID_INPUT");
        assert!(String::from_utf8_lossy(&result.stderr).contains("invalid Nix store path"));
    }
}

#[test]
fn plan_and_switch_reject_conflicting_os_candidates() {
    let f = Fixture::new();
    let file = f.path("vug.star");
    let before = fs::read_to_string(&file).unwrap();
    let declared = "/nix/store/00000000000000000000000000000000-nixos-declared";
    let cli = "/nix/store/11111111111111111111111111111111-nixos-cli";
    let declaration = before.replacen(
        "    return {",
        &format!("    return {{\n        \"os\": {{\"candidate\": \"{declared}\"}},"),
        1,
    );
    assert_ne!(declaration, before);
    fs::write(&file, &declaration).unwrap();

    for command in ["plan", "switch"] {
        let result = f.cmd(&[command, "--os-candidate", cli]);
        assert_eq!(result.status.code(), Some(254), "{result:?}");
        let error: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(error["code"], "INVALID_INPUT");
        assert!(String::from_utf8_lossy(&result.stderr).contains(&format!(
            "--os-candidate {cli} conflicts with os.candidate {declared}"
        )));
    }
}

#[test]
fn internal_signal_delivers_usr1_and_refuses_process_groups() {
    let f = Fixture::new();
    let mut target = Command::new("sh")
        .arg("-c")
        .arg("trap 'exit 23' USR1; echo ready; while :; do sleep 0.01; done")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::BufRead as _;
    let mut ready = String::new();
    std::io::BufReader::new(target.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready.trim(), "ready");
    let invalid = f.cmd(&["internal", "signal", "--signal", "USR1", "--pid", "0"]);
    assert_eq!(invalid.status.code(), Some(252));
    let pid = target.id().to_string();
    let foreign = f.cmd(&[
        "internal",
        "signal",
        "--signal",
        "USR1",
        "--unit",
        "vug-demo.service",
        "--pid",
        &pid,
    ]);
    assert_eq!(foreign.status.code(), Some(254), "{foreign:?}");
    assert!(target.try_wait().unwrap().is_none());
    let output = f.cmd(&["internal", "signal", "--signal", "USR1", "--pid", &pid]);
    if !output.status.success() {
        target.kill().unwrap();
    }
    assert!(output.status.success(), "{output:?}");
    assert_eq!(target.wait().unwrap().code(), Some(23));
}

#[test]
fn recovery_tolerates_truncated_journal_tail_and_skips_precondition_failed_backup_target() {
    let f = Fixture::new();
    assert!(f.perform(&f.plan(), 1).0.status.success());

    fs::write(f.path("demo.txt"), "version 2\n").unwrap();
    let plan = f.plan();
    let id = "00000000-0000-4000-8000-000000000002";
    let op_dir = f.path(&format!("state/vug/operations/{id}"));
    fs::create_dir_all(&op_dir).unwrap();
    fs::set_permissions(&op_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(op_dir.join("plan.json"), &plan).unwrap();

    // Simulate an operation interrupted right after switching `current` to generation 2
    // and hitting `PRECONDITIONS_CHANGED` on `file:demo` because `demo.backup` appeared,
    // followed by a truncated trailing event line on power loss.
    let gen2 = f.path("state/vug/profiles/fixture/generations/2");
    fs::create_dir_all(gen2.join("roots")).unwrap();
    fs::set_permissions(&gen2, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(gen2.join("roots"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(f.path("state/vug/profiles/fixture/last-generation"), "2").unwrap();
    let current_link = f.path("state/vug/profiles/fixture/current");
    fs::remove_file(&current_link).unwrap();
    std::os::unix::fs::symlink("generations/2", &current_link).unwrap();
    fs::write(f.path("home/demo.backup"), "user backup\n").unwrap();

    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned();
    let plan_json: Value = serde_json::from_slice(&plan).unwrap();
    let status = json!({
        "schema_version": 1,
        "operation_id": id,
        "plan_id": plan_json["plan_id"],
        "profile": "fixture",
        "state": "needs_recovery",
        "phase": "finished",
        "code": "IO_ERROR",
        "result_exit_code": 255,
        "from_generation": 1,
        "to_generation": 2,
        "active_generation": 2,
        "journal": format!("operations/{id}/events.jsonl"),
        "units": [],
        "avoided_local_builds": [],
        "recovery": {"action": "recover", "operation_id": id},
        "detail": Value::Null,
        "boot_id": boot,
        "recovery_attempt": 0,
        "sequence": 2,
    });
    fs::write(
        op_dir.join("status.json"),
        serde_json::to_vec(&status).unwrap(),
    )
    .unwrap();
    let events = concat!(
        r#"{"seq":1,"at":"2026-12-22T00:00:00Z","phase":"switching","event":"intent","target":"current","code":null}"#,
        "\n",
        r#"{"seq":2,"at":"2026-12-22T00:00:00Z","phase":"switching","event":"done","target":"current","code":null}"#,
        "\n",
        r#"{"seq":3,"at":"2026-12-22T00:00:01Z","phase":"switching","event":"intent","target":"file:demo","code":null}"#,
        "\n",
        r#"{"seq":4,"at":"2026-12-22T00:00:01Z","phase":"switching","event":"error","target":"file:demo","code":"PRECONDITIONS_CHANGED"}"#,
        "\n",
        r#"{"seq":5,"at":"#
    );
    fs::write(op_dir.join("events.jsonl"), events).unwrap();

    let recover = f.cmd(&["__home-worker", "recover", id]);
    assert_eq!(recover.status.code(), Some(255), "{recover:?}");
    let checked = f.cmd(&["home", "status", "--operation", id]);
    assert!(checked.status.success(), "{checked:?}");
    let final_status: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(final_status["state"], "rolled_back", "{final_status}");
    assert_eq!(final_status["active_generation"], 1);
}

#[test]
fn corrupt_operation_status_is_skipped_mtime_reversal_keeps_order_and_abort_cleans_generation() {
    let f = Fixture::new();
    assert!(f.perform(&f.plan(), 1).0.status.success());

    let corrupt_dir = f.path("state/vug/operations/00000000-0000-4000-8000-000000000999");
    fs::create_dir_all(&corrupt_dir).unwrap();
    fs::set_permissions(&corrupt_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(corrupt_dir.join("status.json"), "{corrupt json").unwrap();

    fs::write(f.path("demo.txt"), "version 2\n").unwrap();
    let (out2, status2) = f.perform(&f.plan(), 2);
    assert!(out2.status.success(), "{out2:?}");
    assert_eq!(status2["active_generation"], 2);

    fs::write(f.path("demo.txt"), "version 3\n").unwrap();
    let (out3, status3) = f.perform(&f.plan(), 3);
    assert!(out3.status.success(), "{out3:?}");
    assert_eq!(status3["active_generation"], 3);

    // Reverse mtime on operation 1 vs operation 3 so mtime sorting would get the wrong latest op.
    let op1_status =
        f.path("state/vug/operations/00000000-0000-4000-8000-000000000001/status.json");
    let op3_status =
        f.path("state/vug/operations/00000000-0000-4000-8000-000000000003/status.json");
    fs::File::open(&op3_status)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000)),
        )
        .unwrap();
    fs::File::open(&op1_status)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(2_000_000_000),
            ),
        )
        .unwrap();

    let prof = f.cmd(&["home", "status", "--profile", "fixture"]);
    assert!(prof.status.success(), "{prof:?}");
    let prof_json: Value = serde_json::from_slice(&prof.stdout).unwrap();
    assert_eq!(
        prof_json["latest"]["operation_id"],
        "00000000-0000-4000-8000-000000000003"
    );

    let gc = f.cmd(&["store", "gc", "--profile", "fixture", "--keep", "1"]);
    assert!(gc.status.success(), "{gc:?}");
    let gc_json: Value = serde_json::from_slice(&gc.stdout).unwrap();
    let kept: Vec<u64> = gc_json["retained_generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert!(kept.contains(&2) && kept.contains(&3), "{gc_json}");

    // Now test aborted forward apply cleanup: tamper with the private store object after planning
    // so fetching/rechecking aborts after `reserve` created generation 4.
    fs::write(f.path("demo.txt"), "version 4\n").unwrap();
    let plan4 = f.plan();
    fs::write(f.path("demo.txt"), "changed after plan\n").unwrap();
    let (aborted_out, aborted_status) = f.perform(&plan4, 4);
    assert_eq!(aborted_out.status.code(), Some(254));
    assert_eq!(aborted_status["state"], "aborted");
    assert!(!f.path("state/vug/profiles/fixture/generations/4").exists());
}

#[test]
fn symlinked_home_directory_plans_and_applies_cleanly() {
    let f = Fixture::new();
    let home_link = f.path("home-symlink");
    std::os::unix::fs::symlink(f.path("home"), &home_link).unwrap();

    let mut plan_cmd = f.command(&["home", "plan"]);
    plan_cmd.env("HOME", &home_link);
    let plan_out = plan_cmd.output().unwrap();
    assert!(plan_out.status.success(), "{plan_out:?}");

    let id = "00000000-0000-4000-8000-000000000010";
    let dir = f.path(&format!("state/vug/operations/{id}"));
    for p in [
        f.path("state/vug"),
        f.path("state/vug/operations"),
        dir.clone(),
    ] {
        fs::create_dir_all(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(dir.join("plan.json"), &plan_out.stdout).unwrap();

    let mut worker_cmd = f.command(&["__home-worker", "apply", id]);
    worker_cmd.env("HOME", &home_link);
    let worker_out = worker_cmd.output().unwrap();
    assert!(worker_out.status.success(), "{worker_out:?}");
    assert_eq!(
        fs::read_to_string(home_link.join("demo")).unwrap(),
        "version 1\n"
    );
}
