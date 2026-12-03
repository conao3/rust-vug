//! `vug record lock`: the management-CI side that turns `vug.star` into a
//! signed `vug.lock` from the Nix evaluation and the trusted caches.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use base64::prelude::{BASE64_STANDARD, Engine};
use clap::Args;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use vug::nix_cache::StorePath;
use vug::nix_cache::signed::{self, Error};
use vug::starlark::digest;

use crate::declaration::Declaration;
use crate::environment::{self as env, E, Failure};
use crate::environment_cli::Output;
use crate::environment_host as host;
use crate::environment_lock::{
    Attribute, ClosureEntry, Eval, FhsMapping, FhsProfile, Lock, Tool, Trust, open_owned,
    store_path,
};

#[derive(Args)]
pub struct LockArgs {
    /// Declaration to lock.
    #[arg(long, default_value = "vug.star")]
    file: PathBuf,
    /// Lock to write (default: vug.lock next to the declaration).
    #[arg(long)]
    lock: Option<PathBuf>,
    /// Nix secret key file (NAME:BASE64) that signs the lock.
    #[arg(long)]
    signing_key: PathBuf,
    /// Fixed runtime tool as ID=STORE_PATH:EXECUTABLE (repeatable; vug is required).
    #[arg(long = "runtime", value_name = "ID=STORE_PATH:EXECUTABLE")]
    runtime: Vec<String>,
    /// Trust configuration (default: $XDG_CONFIG_HOME/vug/trust.toml).
    #[arg(long)]
    trust: Option<PathBuf>,
    /// Target host passed to configure(ctx) (default: this host).
    #[arg(long)]
    host: Option<String>,
    /// Target user passed to configure(ctx) (default: this user).
    #[arg(long)]
    user: Option<String>,
}

pub type Outputs = BTreeMap<String, BTreeMap<String, String>>;

const NIX_EXPRESSION: &str = r#"
let
  request = builtins.fromJSON (builtins.getEnv "VUG_LOCK_REQUEST");
  pkgs = import (builtins.fetchTarball "https://github.com/NixOS/nixpkgs/archive/${request.rev}.tar.gz") {
    inherit (request) system;
    config = {
      allowUnfree = request.allow_unfree;
      permittedInsecurePackages = request.permitted_insecure;
    };
    overlays = [ ];
  };
in
builtins.mapAttrs (
  _: package:
  let
    drv = builtins.foldl' (value: name: value.${name}) pkgs package.attr;
  in
  builtins.listToAttrs (
    map (output: {
      name = output;
      value = drv.${output}.outPath;
    }) package.outputs
  )
) request.packages
"#;

pub fn lock_command(args: &LockArgs) -> Output {
    let (uid, mut ctx) = host::context()?;
    if let Some(name) = &args.host {
        ctx.host = name.clone();
    }
    if let Some(name) = &args.user {
        ctx.user = name.clone();
    }
    let file = env::absolute(&args.file)?;
    let lock_path = env::absolute(
        &args
            .lock
            .clone()
            .unwrap_or_else(|| file.with_file_name("vug.lock")),
    )?;
    let (declaration, _) = env::evaluate(&file, &ctx)?;
    declaration.check_target(&ctx).map_err(Failure::invalid)?;
    let trust_path = match &args.trust {
        Some(path) => env::absolute(path)?,
        None => {
            let home = host::xdg("HOME", Path::new("/"), "")?;
            host::xdg("XDG_CONFIG_HOME", &home, ".config")?.join("vug/trust.toml")
        }
    };
    let trust = Trust::load(&trust_path, uid).map_err(Failure::invalid)?;
    let (key_name, key) = signing_key(&args.signing_key, uid)?;
    let runtime = parse_runtime(&args.runtime)?;
    refuse_overlays(&declaration)?;
    let outputs = evaluate_outputs(&declaration)?;
    let origins = trust
        .candidates(
            &declaration.profile.id,
            declaration.profile.store_backend,
            uid,
        )
        .map_err(Failure::invalid)?;
    let cache = signed::Cache::default();
    let limits = trust.limits();
    let (text, lock) = generate(
        &declaration,
        &trust,
        &outputs,
        runtime,
        (&key_name, &key),
        &origins
            .iter()
            .map(|(url, origin)| (url.clone(), origin.keys().to_vec()))
            .collect::<Vec<_>>(),
        |index, path| cache.narinfo(&origins[index].1, path, limits),
    )?;
    write_atomic(&lock_path, &text)?;
    Ok((
        Some(json!({
            "schema_version": 1,
            "state": "locked",
            "lock_digest": lock.lock_digest,
            "declaration_digest": lock.declaration_digest,
            "closure_paths": lock.closure.len(),
        })),
        0,
    ))
}

fn signing_key(path: &Path, uid: u32) -> Result<(String, SigningKey), E> {
    let path = env::absolute(path)?;
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut open_owned(&path, uid, 0o077, 4096).map_err(Failure::invalid)?,
        &mut text,
    )
    .map_err(Failure::io)?;
    let (name, encoded) = text
        .trim_end_matches('\n')
        .split_once(':')
        .ok_or_else(|| Failure::invalid("signing key must be NAME:BASE64"))?;
    let bytes: [u8; 64] = BASE64_STANDARD
        .decode(encoded)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| Failure::invalid("signing key must hold 64 base64 bytes"))?;
    let key = SigningKey::from_bytes(bytes[..32].try_into().unwrap());
    if key.verifying_key().to_bytes() != bytes[32..] || name.is_empty() {
        return Err(Failure::invalid("inconsistent signing key"));
    }
    Ok((name.to_owned(), key))
}

fn parse_runtime(values: &[String]) -> Result<BTreeMap<String, Tool>, E> {
    let mut runtime = BTreeMap::new();
    for value in values {
        let (id, rest) = value
            .split_once('=')
            .ok_or_else(|| Failure::invalid("runtime must be ID=STORE_PATH:EXECUTABLE"))?;
        let (path, executable) = rest
            .split_once(':')
            .ok_or_else(|| Failure::invalid("runtime must be ID=STORE_PATH:EXECUTABLE"))?;
        store_path(path).map_err(Failure::invalid)?;
        let tool = Tool {
            store_path: path.to_owned(),
            executable: executable.to_owned(),
        };
        if runtime.insert(id.to_owned(), tool).is_some() {
            return Err(Failure::invalid(format!("duplicate runtime {id}")));
        }
    }
    Ok(runtime)
}

fn refuse_overlays(declaration: &Declaration) -> Result<(), E> {
    if !declaration.overlays.is_empty()
        || declaration.packages.values().any(|p| p.overlay.is_some())
    {
        return Err(Failure::invalid(
            "record lock resolves nixpkgs attributes only; overlay packages are not supported",
        ));
    }
    Ok(())
}

pub fn request(declaration: &Declaration) -> Value {
    json!({
        "rev": declaration.nixpkgs.rev,
        "system": declaration.profile.system,
        "allow_unfree": declaration.nixpkgs.allow_unfree,
        "permitted_insecure": declaration.nixpkgs.permitted_insecure,
        "packages": declaration
            .packages
            .iter()
            .map(|(id, p)| (id.clone(), json!({"attr": p.attr, "outputs": p.outputs})))
            .collect::<serde_json::Map<_, _>>(),
    })
}

fn evaluate_outputs(declaration: &Declaration) -> Result<Outputs, E> {
    if declaration.packages.is_empty() {
        return Ok(Outputs::new());
    }
    let output = Command::new(host::nix())
        .args([
            "--extra-experimental-features",
            "nix-command",
            "eval",
            "--json",
            "--impure",
            "--option",
            "allow-import-from-derivation",
            "false",
            "--expr",
            NIX_EXPRESSION,
        ])
        .env("VUG_LOCK_REQUEST", request(declaration).to_string())
        .env_remove("NIXPKGS_CONFIG")
        .env_remove("NIXPKGS_ALLOW_UNFREE")
        .env_remove("NIXPKGS_ALLOW_INSECURE")
        .env_remove("NIXPKGS_ALLOW_BROKEN")
        .env_remove("NIXPKGS_ALLOW_UNSUPPORTED_SYSTEM")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(Failure::io)?;
    if !output.status.success() {
        return Err(Failure::invalid(format!(
            "nix eval failed with {}",
            output.status
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| Failure::invalid(format!("invalid nix eval result: {e}")))
}

type Keys = Vec<(String, ed25519_dalek::VerifyingKey)>;

/// Build, sign and re-validate the lock for `declaration`. `fetch(i, path)`
/// returns the narinfo text of `path` from the `i`th origin, if it has one.
pub fn generate(
    declaration: &Declaration,
    trust: &Trust,
    outputs: &Outputs,
    runtime: BTreeMap<String, Tool>,
    (key_name, key): (&str, &SigningKey),
    origins: &[(String, Keys)],
    fetch: impl Fn(usize, &StorePath) -> Result<Option<String>, Error>,
) -> Result<(String, Lock), E> {
    let mut attributes = BTreeMap::new();
    let mut roots = BTreeSet::new();
    for (id, package) in &declaration.packages {
        let resolved = outputs
            .get(id)
            .filter(|o| o.keys().eq(package.outputs.iter()))
            .ok_or_else(|| Failure::invalid(format!("evaluation lacks outputs of {id}")))?;
        let mut locked = BTreeMap::new();
        for (output, path) in resolved {
            roots.insert(store_path(path).map_err(Failure::invalid)?);
            locked.insert(
                output.clone(),
                crate::environment_lock::Output {
                    store_path: path.clone(),
                },
            );
        }
        attributes.insert(
            id.clone(),
            Attribute {
                attr: package.attr.clone(),
                overlay: package.overlay.clone(),
                outputs: locked,
            },
        );
    }
    for tool in runtime.values() {
        roots.insert(store_path(&tool.store_path).map_err(Failure::invalid)?);
    }
    let limits = trust.limits();
    let mut closure = BTreeMap::new();
    let mut pending: Vec<StorePath> = roots.into_iter().rev().collect();
    while let Some(path) = pending.pop() {
        if closure.contains_key(path.as_str()) {
            continue;
        }
        if closure.len() >= limits.paths {
            return Err(Failure::invalid("closure exceeds path limit"));
        }
        let (url, described) = resolve(&path, origins, &fetch)?;
        pending.extend(
            described
                .object
                .references
                .iter()
                .filter(|r| !closure.contains_key(r.as_str()))
                .cloned(),
        );
        closure.insert(
            path.to_string(),
            ClosureEntry {
                nar_hash: described.object.nar_hash,
                nar_size: described.object.nar_size,
                references: described
                    .object
                    .references
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                substituter_hint: url,
                verified_key_name: described.key_name,
                nar_signature: described.signature,
            },
        );
    }
    let fhs_profiles = declaration
        .fhs_profiles
        .iter()
        .map(|(id, profile)| {
            let runtime_x86_64 = profile
                .runtime_x86_64
                .iter()
                .map(|m| FhsMapping {
                    store_path: attributes[&m.package].outputs[&m.output].store_path.clone(),
                    from: m.from.clone(),
                    to: m.to.clone(),
                })
                .collect();
            (id.clone(), FhsProfile { runtime_x86_64 })
        })
        .collect();
    let mut lock = Lock {
        schema_version: 1,
        declaration_digest: declaration.digest().map_err(Failure::invalid)?,
        lock_digest: String::new(),
        lock_key_name: key_name.to_owned(),
        lock_signature: String::new(),
        eval: Eval {
            nixpkgs_rev: declaration.nixpkgs.rev.clone(),
            system: declaration.profile.system.clone(),
            allow_unfree: declaration.nixpkgs.allow_unfree,
            permitted_insecure: declaration.nixpkgs.permitted_insecure.clone(),
            overlays_digest: digest(&declaration.overlays).map_err(Failure::invalid)?,
        },
        attributes,
        runtime,
        fhs_profiles,
        closure,
    };
    let mut value = serde_json::to_value(&lock).map_err(Failure::io)?;
    let fields = value.as_object_mut().unwrap();
    fields.remove("lock_digest");
    fields.remove("lock_signature");
    lock.lock_digest = digest(&value).map_err(Failure::invalid)?;
    lock.lock_signature = BASE64_STANDARD.encode(
        key.sign(format!("vug.lock/v1\n{}", lock.lock_digest).as_bytes())
            .to_bytes(),
    );
    let text = toml::to_string(&lock).map_err(Failure::io)?;
    let mut reloaded: Lock = toml::from_str(&text).map_err(Failure::io)?;
    reloaded
        .validate(declaration, trust)
        .map_err(Failure::invalid)?;
    Ok((text, lock))
}

fn resolve(
    path: &StorePath,
    origins: &[(String, Keys)],
    fetch: &impl Fn(usize, &StorePath) -> Result<Option<String>, Error>,
) -> Result<(String, signed::Signed), E> {
    let mut transport = None;
    for (index, (url, keys)) in origins.iter().enumerate() {
        match fetch(index, path) {
            Ok(Some(text)) => {
                let described = signed::describe(&text, path, keys).map_err(Failure::invalid)?;
                return Ok((url.clone(), described));
            }
            Ok(None) => (),
            Err(Error::Transport(message)) => transport = Some(message),
            Err(Error::Missing(message) | Error::Invalid(message)) => {
                return Err(Failure::invalid(message));
            }
        }
    }
    Err(transport.map_or_else(|| Failure::missing(path.to_string()), Failure::transport))
}

fn write_atomic(path: &Path, text: &str) -> Result<(), E> {
    let parent = path
        .parent()
        .ok_or_else(|| Failure::invalid("lock path has no parent"))?;
    let mut file = tempfile::Builder::new()
        .prefix(".vug.lock.")
        .tempfile_in(parent)
        .map_err(Failure::io)?;
    file.write_all(text.as_bytes()).map_err(Failure::io)?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))
        .map_err(Failure::io)?;
    file.as_file().sync_all().map_err(Failure::io)?;
    file.persist(path).map_err(|e| Failure::io(e.error))?;
    std::fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(Failure::io)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt as _;

    use super::*;

    const A: &str = "/nix/store/0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-glibc";
    const B: &str = "/nix/store/0bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-libidn";
    const VUG: &str = "/nix/store/0ccccccccccccccccccccccccccccccc-vug";
    const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000";

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[73; 32])
    }

    fn declaration() -> Declaration {
        Declaration::parse(json!({
            "schema_version": 1,
            "profile": {"id": "fixture", "kind": "home", "host": "h", "user": "u",
                        "system": "x86_64-linux", "store_backend": "vug-owned"},
            "nixpkgs": {"rev": "0123456789abcdef0123456789abcdef01234567",
                        "allow_unfree": false, "permitted_insecure": []},
            "packages": {"glibc": {"attr": ["glibc"], "outputs": ["out"]}},
            "fhs_profiles": {"base": {"runtime_x86_64": [
                {"package": "glibc", "output": "out", "from": "lib",
                 "to": "usr/lib"},
                {"package": "glibc", "output": "out", "from": "lib/ld-linux-x86-64.so.2",
                 "to": "usr/lib64/ld-linux-x86-64.so.2"}]}},
            "commands": {"probe": {"package": "glibc", "output": "out",
                                   "executable": "bin/ldd", "fhs_profile": "base",
                                   "bind": ["project-ro"]}},
        }))
        .unwrap()
    }

    fn trust(dir: &Path) -> Trust {
        let public = BASE64_STANDARD.encode(key().verifying_key().to_bytes());
        let path = dir.join("trust.toml");
        std::fs::write(
            &path,
            format!(
                "schema_version = 1\n[lock_keys]\nfixture-lock = \"{public}\"\n\
                 [substituters.\"https://fixture.invalid\"]\nprofiles = [\"fixture\"]\n\
                 [substituters.\"https://fixture.invalid\".keys]\nfixture-cache = \"{public}\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        Trust::load(&path, std::fs::metadata(&path).unwrap().uid()).unwrap()
    }

    fn narinfo(path: &str, references: &[&str], signer: &SigningKey) -> String {
        let refs = references.join(",");
        let signature = BASE64_STANDARD.encode(
            signer
                .sign(format!("1;{path};{HASH};64;{refs}").as_bytes())
                .to_bytes(),
        );
        let basenames = references
            .iter()
            .map(|r| r.trim_start_matches("/nix/store/"))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "StorePath: {path}\nURL: nar/x.nar\nCompression: none\nNarHash: {HASH}\n\
             NarSize: 64\nReferences: {basenames}\nSig: fixture-cache:{signature}\n"
        )
    }

    fn run(signer: &SigningKey, skip: Option<&str>) -> Result<(String, Lock), E> {
        let dir = tempfile::tempdir().unwrap();
        let trust = trust(dir.path());
        let declaration = declaration();
        let outputs = Outputs::from([("glibc".into(), BTreeMap::from([("out".into(), A.into())]))]);
        let runtime = parse_runtime(&[format!("vug={VUG}:bin/vug")]).unwrap();
        let origins = vec![(
            "https://fixture.invalid".to_owned(),
            vec![("fixture-cache".to_owned(), key().verifying_key())],
        )];
        generate(
            &declaration,
            &trust,
            &outputs,
            runtime,
            ("fixture-lock", &key()),
            &origins,
            |_, path| {
                Ok(match path.as_str() {
                    p if Some(p) == skip => None,
                    A => Some(narinfo(A, &[A, B], signer)),
                    B => Some(narinfo(B, &[], signer)),
                    VUG => Some(narinfo(VUG, &[A], signer)),
                    _ => None,
                })
            },
        )
    }

    #[test]
    fn same_inputs_give_the_same_signed_lock() {
        let (first, lock) = run(&key(), None).unwrap();
        let (second, _) = run(&key(), None).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            lock.closure.keys().map(String::as_str).collect::<Vec<_>>(),
            [A, B, VUG]
        );
        let mappings = &lock.fhs_profiles["base"].runtime_x86_64;
        assert_eq!(mappings.len(), 2);
        assert!(mappings.iter().all(|m| m.store_path == A));
        assert_eq!(mappings[1].to, "usr/lib64/ld-linux-x86-64.so.2");
        assert_eq!(lock.closure[A].references, [A, B]);
    }

    #[test]
    fn rejects_untrusted_signatures_and_missing_references() {
        let other = SigningKey::from_bytes(&[5; 32]);
        assert_eq!(run(&other, None).unwrap_err().code, "INVALID_INPUT");
        let missing = run(&key(), Some(B)).unwrap_err();
        assert_eq!(missing.code, "CACHE_MISSING");
        assert_eq!(missing.detail["store_path"], B);
    }

    #[test]
    fn requires_the_fixed_vug_runtime_and_complete_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let trust = trust(dir.path());
        let fetch = |_: usize, path: &StorePath| Ok(Some(narinfo(path.as_str(), &[], &key())));
        let origins = vec![(
            "https://fixture.invalid".to_owned(),
            vec![("fixture-cache".to_owned(), key().verifying_key())],
        )];
        let outputs = Outputs::from([("glibc".into(), BTreeMap::from([("out".into(), A.into())]))]);
        let error = generate(
            &declaration(),
            &trust,
            &outputs,
            BTreeMap::new(),
            ("fixture-lock", &key()),
            &origins,
            fetch,
        )
        .unwrap_err();
        assert!(error.message.contains("vug runtime"), "{}", error.message);
        let error = generate(
            &declaration(),
            &trust,
            &Outputs::new(),
            parse_runtime(&[format!("vug={VUG}:bin/vug")]).unwrap(),
            ("fixture-lock", &key()),
            &origins,
            fetch,
        )
        .unwrap_err();
        assert!(error.message.contains("glibc"), "{}", error.message);
    }

    #[test]
    fn atomic_write_replaces_the_lock_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vug.lock");
        std::fs::write(&path, "old").unwrap();
        write_atomic(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn evaluation_request_carries_only_declared_inputs() {
        assert_eq!(
            request(&declaration()),
            json!({"rev": "0123456789abcdef0123456789abcdef01234567",
                   "system": "x86_64-linux", "allow_unfree": false,
                   "permitted_insecure": [],
                   "packages": {"glibc": {"attr": ["glibc"], "outputs": ["out"]}}})
        );
    }
}
