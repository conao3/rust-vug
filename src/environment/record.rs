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
use crate::environment::cli::Output;
use crate::environment::host;
use crate::environment::lock::{
    Attribute, ClosureEntry, Eval, FhsMapping, FhsProfile, Lock, Tool, Trust, open_owned,
    store_path,
};
use crate::environment::{self as env, E, Failure, tools};
use crate::registry::OverlayRecord;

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
    /// Fixed runtime tool as ID=STORE_PATH:EXECUTABLE[=DRV_PATH] (repeatable; vug is required).
    #[arg(long = "runtime", value_name = "ID=STORE_PATH:EXECUTABLE[=DRV_PATH]")]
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
    /// Overlay registry checkout as ID=DIR (repeatable; one per declared overlay).
    #[arg(long = "registry", value_name = "ID=DIR")]
    registry: Vec<String>,
    /// Build a package locally when its output or a closure reference is missing from all trusted caches.
    #[arg(long)]
    allow_local_build: bool,
}

pub type Outputs = BTreeMap<String, BTreeMap<String, String>>;

const NIX_EXPRESSION: &str = r#"
let
  request = builtins.fromJSON (builtins.readFile (builtins.getEnv "VUG_LOCK_REQUEST_FILE"));
  base = import (builtins.fetchTarball "https://github.com/NixOS/nixpkgs/archive/${request.rev}.tar.gz") {
    inherit (request) system;
    config = {
      allowUnfree = request.allow_unfree;
      permittedInsecurePackages = request.permitted_insecure;
    };
    overlays = [ ];
  };
  lib = base.lib;
  applyAt = final: set: path: make:
    let
      k = builtins.head path;
      rest = builtins.tail path;
      next = attrs:
        if rest == [ ] then make final (attrs.${k} or null)
        else applyAt final (attrs.${k} or { }) rest make;
    in
    if set ? overrideScope then
      set.overrideScope (_sfinal: sprev: { ${k} = next sprev; })
    else
      set // { ${k} = next set; };
  recipe = pkgs: prev: r:
    let
      src =
        if r.source ? rev && r.source.rev != null then
          builtins.fetchGit { url = lib.removePrefix "git+" r.source.url; inherit (r.source) rev; }
        else
          pkgs.fetchurl { inherit (r.source) url sha256; };
      patches = map (p: builtins.path { inherit (p) path sha256; recursive = false; }) r.patches;
    in
    if r.recipe_path != null then
      (import (builtins.path { path = r.recipe_path; sha256 = r.recipe_sha256; recursive = false; })) {
        inherit pkgs prev patches src;
        inherit (r) version;
      }
    else if r.recipe == "nix-package" then
      prev.overrideAttrs (old: {
        inherit (r) version;
        inherit src;
        patches = (old.patches or [ ]) ++ patches;
      })
    else
      pkgs.stdenv.mkDerivation {
        pname = lib.last r.attr;
        inherit (r) version;
        inherit src patches;
        nativeBuildInputs = [ pkgs.autoPatchelfHook ];
        buildInputs = [ pkgs.stdenv.cc.cc.lib ];
        dontConfigure = true;
        dontBuild = true;
        installPhase = "runHook preInstall; mkdir -p $out; cp -r . $out; runHook postInstall";
      };
  pkgs = base.appendOverlays (map (r: final: prev:
    let
      head = builtins.head r.attr;
      rest = builtins.tail r.attr;
    in
    {
      ${head} =
        if rest == [ ] then recipe final (prev.${head} or null) r
        else applyAt final (prev.${head} or { }) rest (pkgs: old: recipe pkgs old r);
    }
  ) (request.overlay_packages or [ ]));
  redistributable = drv: builtins.all (l: l.redistributable or l.free or true) (lib.toList (drv.meta.license or [ ]));
in
builtins.mapAttrs (
  _: package:
  let
    drv = lib.attrByPath package.attr null pkgs;
    outputs = builtins.listToAttrs (
      map (output: {
        name = output;
        value = if drv ? ${output} then drv.${output}.outPath else throw "missing output ${output}";
      }) package.outputs
    );
    evaluated = builtins.tryEval (builtins.deepSeq outputs outputs);
  in
  if drv == null || !evaluated.success then
    { ok = false; }
  else
    { ok = true; outputs = evaluated.value; drvPath = drv.drvPath or null; redistributable = redistributable drv; }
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
    let file = env::checked::absolute(&args.file)?;
    let lock_path = env::checked::absolute(
        &args
            .lock
            .clone()
            .unwrap_or_else(|| file.with_file_name("vug.lock")),
    )?;
    let (declaration, _) = env::evaluate(&file, &ctx)?;
    declaration.check_target(&ctx).map_err(Failure::invalid)?;
    let trust_path = match &args.trust {
        Some(path) => env::checked::absolute(path)?,
        None => {
            let home = host::xdg("HOME", Path::new("/"), "")?;
            host::xdg("XDG_CONFIG_HOME", &home, ".config")?.join("vug/trust.toml")
        }
    };
    let trust = Trust::load(&trust_path, uid).map_err(Failure::invalid)?;
    let (key_name, key) = signing_key(&args.signing_key, uid)?;
    let mut runtime = parse_runtime(&args.runtime)?;
    if args.allow_local_build {
        for tool in runtime.values_mut() {
            if tool.drv_path.is_none() {
                tool.drv_path = host::daemon_deriver(&tool.store_path);
            }
        }
    }
    let overlay_packages = overlay_packages(&declaration, &args.registry)?;
    let evaluated = evaluate_outputs(&declaration, &overlay_packages)?;
    let origins = trust
        .candidates(
            &declaration.profile.id,
            declaration.profile.store_backend,
            uid,
        )
        .map_err(Failure::invalid)?;
    let cache = signed::Cache::default();
    let limits = trust.limits();
    let urls = trust.daemon_urls(&declaration.profile.id).join(" ");
    let mut build_roots = BTreeSet::new();
    let mut build_dir = None;
    let (text, lock) = generate(
        &declaration,
        &trust,
        &evaluated,
        runtime,
        (&key_name, &key),
        (
            &origins
                .iter()
                .map(|(url, origin)| (url.clone(), origin.keys().to_vec()))
                .collect::<Vec<_>>(),
            |index, path| cache.narinfo(&origins[index].1, path, limits),
        ),
        |path, drv_path| {
            if !args.allow_local_build {
                return Ok(None);
            }
            if std::fs::symlink_metadata(path.as_str()).is_err()
                && build_roots.insert(drv_path.to_owned())
            {
                let dir = match &build_dir {
                    Some(dir) => dir,
                    None => build_dir.insert(
                        tempfile::tempdir_in(lock_path.parent().unwrap()).map_err(Failure::io)?,
                    ),
                };
                host::realise_derivation(
                    drv_path,
                    &urls,
                    &dir.path().join(build_roots.len().to_string()),
                )?;
            }
            host::daemon_path_info(path.as_str()).map(Some)
        },
    )?;
    realise(&lock, &trust, &declaration.profile.id)?;
    check_abi(
        &lock,
        &crate::environment::abi::Store {
            root: PathBuf::from("/nix/store"),
        },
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
    let path = env::checked::absolute(path)?;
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
        let (id, rest) = value.split_once('=').ok_or_else(|| {
            Failure::invalid("runtime must be ID=STORE_PATH:EXECUTABLE[=DRV_PATH]")
        })?;
        let (path, exec_and_drv) = rest.split_once(':').ok_or_else(|| {
            Failure::invalid("runtime must be ID=STORE_PATH:EXECUTABLE[=DRV_PATH]")
        })?;
        let (executable, drv_path) = match exec_and_drv.split_once('=') {
            Some((exec, drv)) => {
                crate::environment::lock::derivation_path(drv).map_err(Failure::invalid)?;
                (exec, Some(drv.to_owned()))
            }
            None => (exec_and_drv, None),
        };
        store_path(path).map_err(Failure::invalid)?;
        let tool = Tool {
            store_path: path.to_owned(),
            executable: executable.to_owned(),
            drv_path,
        };
        if runtime.insert(id.to_owned(), tool).is_some() {
            return Err(Failure::invalid(format!("duplicate runtime {id}")));
        }
    }
    Ok(runtime)
}

/// The overlay records of `declaration`, read from the `ID=DIR` registry checkouts.
fn overlay_packages(declaration: &Declaration, registries: &[String]) -> Result<Vec<Value>, E> {
    overlay_packages_with(declaration, registries, crate::registry::overlay_record)
}

fn overlay_packages_with(
    declaration: &Declaration,
    registries: &[String],
    read: impl Fn(&Path, &str, &str, bool) -> Result<OverlayRecord, String>,
) -> Result<Vec<Value>, E> {
    let mut dirs = BTreeMap::new();
    for value in registries {
        let (id, dir) = value
            .split_once('=')
            .ok_or_else(|| Failure::invalid("--registry must be ID=DIR"))?;
        if dirs
            .insert(id.to_owned(), env::checked::absolute(Path::new(dir))?)
            .is_some()
        {
            return Err(Failure::invalid(format!("duplicate registry {id}")));
        }
    }
    let mut records = Vec::new();
    for (id, package) in &declaration.packages {
        let Some(overlay_id) = &package.overlay else {
            continue;
        };
        let overlay = declaration
            .overlays
            .iter()
            .find(|o| &o.id == overlay_id)
            .ok_or_else(|| Failure::invalid(format!("{id} names an undeclared overlay")))?;
        let dir = dirs
            .get(overlay_id)
            .ok_or_else(|| Failure::invalid(format!("--registry {overlay_id}=DIR is required")))?;
        let files = registry_files(dir, &overlay.registry_rev)?;
        if digest(&files).map_err(Failure::invalid)? != overlay.digest {
            return Err(Failure::invalid(format!(
                "registry {overlay_id} does not match its declared revision and digest"
            )));
        }
        let OverlayRecord {
            package: metadata,
            record,
            recipe,
            patches,
        } = read(
            dir,
            package.record.as_deref().unwrap_or_default(),
            package.version.as_deref().unwrap_or_default(),
            overlay.visibility == crate::declaration::Visibility::Private,
        )
        .map_err(|e| Failure::invalid(format!("overlay record for {id}: {e}")))?;
        if metadata.nix_system != declaration.profile.system
            || record.nixpkgs_rev != declaration.nixpkgs.rev
            || metadata.nix_attribute != package.attr
            || metadata.outputs != package.outputs
            || (metadata.visibility == crate::declaration::Visibility::Private
                && overlay.visibility != crate::declaration::Visibility::Private)
        {
            return Err(Failure::invalid(format!(
                "overlay record for {id} does not match the declared package"
            )));
        }
        if let Some((_, sha256)) = &recipe
            && files.get(&metadata.recipe) != Some(sha256)
        {
            return Err(Failure::invalid(format!(
                "recipe for {id} is not pinned by the registry digest"
            )));
        }
        let (recipe_path, recipe_sha256) = recipe.unzip();
        records.push(json!({
            "attr": package.attr,
            "version": record.version,
            "recipe": metadata.recipe,
            "recipe_path": recipe_path,
            "recipe_sha256": recipe_sha256,
            "source": record.source,
            "patches": patches
                .iter()
                .map(|(path, sha256)| json!({"path": path, "sha256": sha256}))
                .collect::<Vec<_>>(),
        }));
    }
    Ok(records)
}

/// Map each tracked file to its SHA-256 in a clean checkout of `rev`.
fn registry_files(dir: &Path, rev: &str) -> Result<BTreeMap<String, String>, E> {
    let git = |args: &[&str]| -> Result<Vec<u8>, E> {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(Failure::io)?;
        if !output.status.success() {
            return Err(Failure::invalid(format!(
                "git {} failed in a registry",
                args[0]
            )));
        }
        Ok(output.stdout)
    };
    if String::from_utf8_lossy(&git(&["rev-parse", "HEAD"])?).trim() != rev
        || !git(&["status", "--porcelain", "--untracked-files=all"])?.is_empty()
    {
        return Err(Failure::invalid(
            "registry checkout is not the declared clean revision",
        ));
    }
    let mut files = BTreeMap::new();
    for name in git(&["ls-files", "-z"])?
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
    {
        let name = String::from_utf8(name.to_vec()).map_err(Failure::invalid)?;
        let bytes = vug::starlark::read_beneath(dir, Path::new(&name), 16 * 1024 * 1024)
            .map_err(Failure::invalid)?;
        files.insert(name, vug::starlark::sha256(&bytes));
    }
    Ok(files)
}

/// Downloads the locked closure into the CI store without building anything.
fn realise(lock: &Lock, trust: &Trust, profile: &str) -> Result<(), E> {
    let missing: Vec<&String> = lock
        .closure
        .keys()
        .filter(|p| std::fs::symlink_metadata(p).is_err())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let status = Command::new(tools::nix_store()?)
        .args([
            "--option", "max-jobs", "0", "--option", "builders", "", "--option", "fallback",
            "false",
        ])
        .args([
            "--option",
            "substituters",
            &trust.daemon_urls(profile).join(" "),
        ])
        .arg("--realise")
        .args(&missing)
        .stdout(Stdio::null())
        .status()
        .map_err(Failure::io)?;
    if !status.success() {
        return Err(Failure::unresolved(
            "cache_missing",
            "closure could not be substituted for the ABI check",
        ));
    }
    Ok(())
}

fn check_abi(lock: &Lock, store: &crate::environment::abi::Store) -> Result<(), E> {
    let abi_error = |e| Failure::invalid(format!("ABI check failed: {e}"));
    for attribute in lock.attributes.values() {
        let outputs = attribute
            .outputs
            .values()
            .map(|o| o.store_path.as_str())
            .collect::<Vec<_>>();
        let plugins = attribute
            .plugins
            .iter()
            .map(|p| Path::new(&attribute.outputs[&p.output].store_path).join(&p.path))
            .collect::<Vec<_>>();
        crate::environment::abi::check_package(store, &outputs, &plugins).map_err(abi_error)?;
    }
    let fhs = lock
        .fhs_profiles
        .values()
        .flat_map(|p| p.runtime_x86_64.iter())
        .map(|m| (Path::new(&m.store_path).join(&m.from), m.to.as_str()));
    crate::environment::abi::check_fhs(store, fhs).map_err(abi_error)
}

pub fn request(declaration: &Declaration, overlay_packages: &[Value]) -> Value {
    let mut request = json!({
        "rev": declaration.nixpkgs.rev,
        "system": declaration.profile.system,
        "allow_unfree": declaration.nixpkgs.allow_unfree,
        "permitted_insecure": declaration.nixpkgs.permitted_insecure,
        "packages": declaration
            .packages
            .iter()
            .map(|(id, p)| (id.clone(), json!({"attr": p.attr, "outputs": p.outputs})))
            .collect::<serde_json::Map<_, _>>(),
    });
    if !overlay_packages.is_empty() {
        request["overlay_packages"] = json!(overlay_packages);
    }
    request
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Evaluated {
    ok: bool,
    #[serde(default)]
    outputs: BTreeMap<String, String>,
    #[serde(default)]
    redistributable: bool,
    #[serde(default)]
    drv_path: Option<String>,
}

#[derive(Default)]
struct Evaluation {
    outputs: Outputs,
    denied: BTreeSet<String>,
    derivations: BTreeMap<String, String>,
}

/// Output paths per package and the packages whose licenses deny redistribution.
fn write_request_file(
    declaration: &Declaration,
    overlay_packages: &[Value],
) -> Result<tempfile::NamedTempFile, E> {
    let mut file = tempfile::NamedTempFile::new().map_err(Failure::io)?;
    let payload =
        serde_json::to_vec(&request(declaration, overlay_packages)).map_err(Failure::io)?;
    file.write_all(&payload).map_err(Failure::io)?;
    file.flush().map_err(Failure::io)?;
    Ok(file)
}

fn evaluate_outputs(
    declaration: &Declaration,
    overlay_packages: &[Value],
) -> Result<Evaluation, E> {
    if declaration.packages.is_empty() {
        return Ok(Default::default());
    }
    let request_file = write_request_file(declaration, overlay_packages)?;
    let output = Command::new(tools::nix()?)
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
        .env("VUG_LOCK_REQUEST_FILE", request_file.path())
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
    let evaluated: BTreeMap<String, Evaluated> = serde_json::from_slice(&output.stdout)
        .map_err(|e| Failure::invalid(format!("invalid nix eval result: {e}")))?;
    let mut result = Evaluation::default();
    for (id, package) in evaluated {
        if !package.ok {
            return Err(Failure::unresolved("evaluation_refused", &id));
        }
        if !package.redistributable {
            result.denied.insert(id.clone());
        }
        if let Some(drv_path) = package.drv_path {
            crate::environment::lock::derivation_path(&drv_path).map_err(Failure::invalid)?;
            result.derivations.insert(id.clone(), drv_path);
        }
        result.outputs.insert(id, package.outputs);
    }
    Ok(result)
}

type Keys = Vec<(String, ed25519_dalek::VerifyingKey)>;

/// Build, sign and re-validate the lock for `declaration`. `fetch(i, path)`
/// returns the narinfo text of `path` from the `i`th origin, if it has one.
fn generate(
    declaration: &Declaration,
    trust: &Trust,
    evaluated: &Evaluation,
    runtime: BTreeMap<String, Tool>,
    (key_name, key): (&str, &SigningKey),
    (origins, fetch): (
        &[(String, Keys)],
        impl Fn(usize, &StorePath) -> Result<Option<String>, Error>,
    ),
    mut local: impl FnMut(&StorePath, &str) -> Result<Option<host::PathInfo>, E>,
) -> Result<(String, Lock), E> {
    let mut attributes = BTreeMap::new();
    let mut roots = BTreeSet::new();
    let mut owners = BTreeMap::new();
    let mut derivations = BTreeMap::new();
    for (id, package) in &declaration.packages {
        let resolved = evaluated
            .outputs
            .get(id)
            .filter(|o| o.keys().eq(package.outputs.iter()))
            .ok_or_else(|| Failure::invalid(format!("evaluation lacks outputs of {id}")))?;
        let mut locked = BTreeMap::new();
        for (output, path) in resolved {
            roots.insert(store_path(path).map_err(Failure::invalid)?);
            owners.insert(path.clone(), id.as_str());
            if let Some(drv_path) = evaluated.derivations.get(id) {
                derivations.entry(path.clone()).or_insert(drv_path.as_str());
            }
            locked.insert(
                output.clone(),
                crate::environment::lock::Output {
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
                drv_path: evaluated.derivations.get(id).cloned(),
                plugins: package.plugins.clone(),
            },
        );
    }
    for tool in runtime.values() {
        if let Some(drv_path) = &tool.drv_path {
            derivations
                .entry(tool.store_path.clone())
                .or_insert(drv_path.as_str());
        }
    }
    let limits = trust.limits();
    let mut closure = BTreeMap::new();
    let mut pending: Vec<_> = runtime
        .values()
        .map(|tool| {
            store_path(&tool.store_path)
                .map(|path| (path, tool.drv_path.as_deref()))
                .map_err(Failure::invalid)
        })
        .collect::<Result<_, _>>()?;
    // Walk package roots with a derivation before standalone runtime roots.
    let mut package_roots = roots
        .into_iter()
        .rev()
        .map(|path| {
            let drv_path = derivations.get(path.as_str()).copied();
            (path, drv_path)
        })
        .collect::<Vec<_>>();
    package_roots.sort_by_key(|(_, drv_path)| drv_path.is_some());
    pending.extend(package_roots);
    while let Some((path, inherited_drv)) = pending.pop() {
        if closure.contains_key(path.as_str()) {
            continue;
        }
        if closure.len() >= limits.paths {
            return Err(Failure::invalid("closure exceeds path limit"));
        }
        let drv_path = derivations.get(path.as_str()).copied().or(inherited_drv);
        let entry = match resolve(&path, origins, &fetch) {
            Ok((url, described)) => ClosureEntry {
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
                local_build: false,
            },
            Err(error) if error.code == "CACHE_MISSING" => {
                let metadata = drv_path
                    .map(|drv| local(&path, drv))
                    .transpose()?
                    .flatten()
                    .ok_or_else(|| match owners.get(path.as_str()) {
                        Some(id) if evaluated.denied.contains(*id) => {
                            Failure::unresolved("redistribution_denied", id)
                        }
                        Some(id) => Failure::unresolved("not_built", id),
                        None => Failure::unresolved("cache_missing", path.as_str()),
                    })?;
                ClosureEntry {
                    nar_hash: metadata.nar_hash,
                    nar_size: metadata.nar_size,
                    references: metadata.references.into_iter().collect(),
                    substituter_hint: String::new(),
                    verified_key_name: String::new(),
                    nar_signature: String::new(),
                    local_build: true,
                }
            }
            Err(error) => return Err(error),
        };
        for reference in entry.references.iter().rev() {
            if reference != path.as_str() && !closure.contains_key(reference) {
                pending.push((store_path(reference).map_err(Failure::invalid)?, drv_path));
            }
        }
        closure.insert(path.to_string(), entry);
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
    let mut invalid = None;
    for (index, (url, keys)) in origins.iter().enumerate() {
        match fetch(index, path) {
            Ok(Some(text)) => match signed::describe(&text, path, keys) {
                Ok(described) => return Ok((url.clone(), described)),
                Err(message) => invalid = Some(message),
            },
            Ok(None) | Err(Error::Missing(_)) => (),
            Err(Error::Transport(message)) => transport = Some(message),
            Err(Error::Invalid(message)) => invalid = Some(message),
        }
    }
    if let Some(message) = invalid {
        return Err(Failure::invalid(message));
    }
    Err(transport.map_or_else(
        || Failure::missing(path.to_string()),
        |message| {
            let mut error = Failure::unresolved("unavailable_unknown", path.as_str());
            error.message = format!("unavailable_unknown: {message}");
            error
        },
    ))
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
        run_denied(signer, skip, &BTreeSet::new())
    }

    fn run_denied(
        signer: &SigningKey,
        skip: Option<&str>,
        denied: &BTreeSet<String>,
    ) -> Result<(String, Lock), E> {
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
            &Evaluation {
                outputs,
                denied: denied.clone(),
                ..Evaluation::default()
            },
            runtime,
            ("fixture-lock", &key()),
            (&origins, |_, path| {
                Ok(match path.as_str() {
                    p if Some(p) == skip => None,
                    A => Some(narinfo(A, &[A, B], signer)),
                    B => Some(narinfo(B, &[], signer)),
                    VUG => Some(narinfo(VUG, &[A], signer)),
                    _ => None,
                })
            }),
            |_, _| Ok(None),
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
        assert_eq!(missing.detail["classification"], "cache_missing");
        assert_eq!(missing.detail["target"], B);
        let root = run(&key(), Some(A)).unwrap_err();
        assert_eq!(root.detail["classification"], "not_built");
        assert_eq!(root.detail["target"], "glibc");
        let unfree =
            run_denied(&key(), Some(A), &BTreeSet::from(["glibc".to_owned()])).unwrap_err();
        assert_eq!(unfree.detail["classification"], "redistribution_denied");
    }

    #[test]
    fn a_missing_reference_can_be_recorded_from_the_locked_derivation() {
        const DRV: &str = "/nix/store/44444444444444444444444444444444-fixture.drv";
        let dir = tempfile::tempdir().unwrap();
        let trust = trust(dir.path());
        let declaration = declaration();
        let evaluated = Evaluation {
            outputs: Outputs::from([("glibc".into(), BTreeMap::from([("out".into(), A.into())]))]),
            derivations: BTreeMap::from([("glibc".into(), DRV.into())]),
            ..Evaluation::default()
        };
        let origins = vec![(
            "https://fixture.invalid".to_owned(),
            vec![("fixture-cache".to_owned(), key().verifying_key())],
        )];
        let mut built = vec![];
        let (text, mut lock) = generate(
            &declaration,
            &trust,
            &evaluated,
            parse_runtime(&[format!("vug={VUG}:bin/vug")]).unwrap(),
            ("fixture-lock", &key()),
            (&origins, |_, path| {
                Ok(match path.as_str() {
                    A => Some(narinfo(A, &[B], &key())),
                    VUG => Some(narinfo(VUG, &[], &key())),
                    _ => None,
                })
            }),
            |path, drv| {
                built.push((path.to_string(), drv.to_owned()));
                Ok(Some(host::PathInfo {
                    nar_hash: HASH.into(),
                    nar_size: 64,
                    references: BTreeSet::new(),
                    deriver: None,
                }))
            },
        )
        .unwrap();
        assert_eq!(built, [(B.into(), DRV.into())]);
        assert!(lock.closure[B].local_build);
        assert!(lock.closure[B].nar_signature.is_empty());
        assert_eq!(lock.attributes["glibc"].drv_path.as_deref(), Some(DRV));
        assert!(text.contains("local_build = true"));
        lock.closure.get_mut(B).unwrap().local_build = false;
        assert!(lock.validate(&declaration, &trust).is_err());

        // A fixed runtime with its own derivation can also be locked as local_build.
        let mut built_runtime = Vec::new();
        let (_, mut rt_lock) = generate(
            &declaration,
            &trust,
            &Evaluation {
                outputs: Outputs::from([(
                    "glibc".into(),
                    BTreeMap::from([("out".into(), A.into())]),
                )]),
                derivations: BTreeMap::from([("glibc".into(), DRV.into())]),
                denied: BTreeSet::new(),
            },
            parse_runtime(&[format!("vug={VUG}:bin/vug={DRV}")]).unwrap(),
            ("fixture-lock", &key()),
            (&origins, |_, path| {
                Ok((path.as_str() == A).then(|| narinfo(A, &[], &key())))
            }),
            |path, drv| {
                built_runtime.push((path.to_string(), drv.to_owned()));
                Ok(Some(host::PathInfo {
                    nar_hash: HASH.into(),
                    nar_size: 64,
                    references: BTreeSet::new(),
                    deriver: None,
                }))
            },
        )
        .unwrap();
        assert_eq!(built_runtime, [(VUG.into(), DRV.into())]);
        assert!(rt_lock.closure[VUG].local_build);
        assert_eq!(rt_lock.runtime["vug"].drv_path.as_deref(), Some(DRV));
        assert!(rt_lock.validate(&declaration, &trust).is_ok());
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
            &Evaluation {
                outputs,
                ..Evaluation::default()
            },
            BTreeMap::new(),
            ("fixture-lock", &key()),
            (&origins, fetch),
            |_, _| Ok(None),
        )
        .unwrap_err();
        assert!(error.message.contains("vug runtime"), "{}", error.message);
        let error = generate(
            &declaration(),
            &trust,
            &Evaluation::default(),
            parse_runtime(&[format!("vug={VUG}:bin/vug")]).unwrap(),
            ("fixture-lock", &key()),
            (&origins, fetch),
            |_, _| Ok(None),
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

    const CUSTOM_RECIPE: &str = r#"
{ pkgs, prev, patches, src, version }:
assert prev == null;
assert patches == [ ] && src == "fixture source" && pkgs ? fetchurl;
{ out.outPath = version; }
"#;

    fn overlay_registry(dir: &Path, attrs: &[&str]) -> String {
        let package = dir.join("packages/to/tool");
        std::fs::create_dir_all(package.join("versions")).unwrap();
        std::fs::create_dir(dir.join("recipes")).unwrap();
        std::fs::write(dir.join("recipes/tool.nix"), CUSTOM_RECIPE).unwrap();
        std::fs::create_dir(package.join("patches")).unwrap();
        let patch = b"fixture patch";
        std::fs::write(package.join("patches/fix.patch"), patch).unwrap();
        std::fs::write(
            package.join("package.star"),
            format!(
                "PACKAGE = {}\n",
                json!({
                    "schema_version": 1, "name": "tool", "license": "MIT",
                    "visibility": "private", "reason": "private", "recipe": "recipes/tool.nix",
                    "nix_system": "x86_64-linux", "nix_attribute": attrs, "outputs": ["out"],
                    "upstream": {"sources": ["https://example.org/tool/"]},
                })
            ),
        )
        .unwrap();
        std::fs::write(
            package.join("versions/1.0.star"),
            format!("RECORD = {}\n", json!({
                "schema_version": 1, "version": "1.0",
                "nixpkgs_rev": "0123456789abcdef0123456789abcdef01234567",
                "source": {"url": "https://example.org/tool/tool-1.0.tar.gz", "sha256": "a".repeat(64)},
                "patches": [{"file": "fix.patch", "sha256": vug::starlark::sha256(patch)}],
            })),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "fixture"]);
        let head = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(head.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn overlay_packages_resolve_through_the_pinned_registry() {
        let dir = tempfile::tempdir().unwrap();
        let rev = overlay_registry(dir.path(), &["tool"]);
        let digest = digest(&registry_files(dir.path(), &rev).unwrap()).unwrap();
        let declare = |digest: &str| {
            let mut value = serde_json::to_value(declaration()).unwrap();
            value["overlays"] = json!([{"id": "team", "visibility": "private",
                                        "registry_rev": rev, "digest": digest}]);
            value["packages"]["tool"] = json!({"attr": ["tool"], "outputs": ["out"],
                "overlay": "team", "record": "tool", "version": "1.0"});
            Declaration::parse(value).unwrap()
        };
        let registry = [format!("team={}", dir.path().display())];
        let records = overlay_packages(&declare(&digest), &registry).unwrap();
        assert_eq!(
            records[0]["patches"][0]["sha256"],
            vug::starlark::sha256(b"fixture patch")
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["recipe"], "recipes/tool.nix");
        assert_eq!(
            records[0]["recipe_path"],
            json!(dir.path().join("recipes/tool.nix"))
        );
        assert_eq!(
            records[0]["recipe_sha256"],
            vug::starlark::sha256(CUSTOM_RECIPE.as_bytes())
        );
        assert_eq!(
            records[0]["source"]["url"],
            "https://example.org/tool/tool-1.0.tar.gz"
        );
        assert!(overlay_packages(&declare(&"0".repeat(64)), &registry).is_err());
        assert!(overlay_packages(&declare(&digest), &[]).is_err());
        std::fs::write(dir.path().join("stray"), "x").unwrap();
        assert!(registry_files(dir.path(), &rev).is_err());
    }

    #[test]
    fn a_nested_overlay_attribute_passes_through_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let rev = overlay_registry(dir.path(), &["python3Packages", "tool"]);
        let digest = digest(&registry_files(dir.path(), &rev).unwrap()).unwrap();
        let mut value = serde_json::to_value(declaration()).unwrap();
        value["overlays"] = json!([{"id": "team", "visibility": "private",
                                    "registry_rev": rev, "digest": digest}]);
        value["packages"]["tool"] = json!({"attr": ["python3Packages", "tool"],
            "outputs": ["out"], "overlay": "team", "record": "tool", "version": "1.0"});
        let declaration = Declaration::parse(value).unwrap();
        let registry = [format!("team={}", dir.path().display())];
        let records = overlay_packages(&declaration, &registry).unwrap();
        assert_eq!(records[0]["attr"], json!(["python3Packages", "tool"]));
    }

    #[test]
    fn nested_overlay_rebinds_scope_siblings_in_nix_eval() {
        // Substitute a self-contained package set and request. The evaluator
        // still runs the production overlay, recipe, and output lookup.
        let fixture = r#"
let
  record = attr: version: {
    inherit attr version;
    recipe = "nix-package";
    recipe_path = null;
    source = { url = "unused"; sha256 = "unused"; };
    patches = [ ];
  };
  package = attr: { inherit attr; outputs = [ "out" ]; };
  request = {
    overlay_packages = [
      (record [ "scope" "leaf" ] "scoped")
      (record [ "plain" "nested" "leaf" ] "nested")
      (record [ "hello" ] "top")
    ];
    packages = {
      leaf = package [ "scope" "leaf" ];
      sibling = package [ "scope" "sibling" ];
      nested = package [ "plain" "nested" "leaf" ];
      hello = package [ "hello" ];
    };
  };
  mkPackage = name: {
    out.outPath = name;
    overrideAttrs = change: mkPackage (change { }).version;
  };
  makeScope = make:
    let scope = make scope // {
      overrideScope = overlay: makeScope (final: make final // overlay final (make final));
    };
    in scope;
  base = {
    lib = {
      attrByPath = path: default: set:
        if path == [ ] then set
        else if set ? ${builtins.head path} then
          base.lib.attrByPath (builtins.tail path) default set.${builtins.head path}
        else default;
      toList = value: value;
    };
    appendOverlays = overlays:
      let
        initial = {
          scope = makeScope (final: {
            leaf = mkPackage "base leaf";
            sibling = final.leaf;
          });
          plain.nested.leaf = mkPackage "base nested";
          hello = mkPackage "base hello";
        };
        final = builtins.foldl' (prev: overlay: prev // overlay final prev) initial overlays;
      in final;
  };
"#;
        let result = evaluate_fixture(fixture, "dummy://");
        for (package, version) in [
            ("leaf", "scoped"),
            ("sibling", "scoped"),
            ("nested", "nested"),
            ("hello", "top"),
        ] {
            assert_eq!(result[package]["outputs"]["out"], version, "{result}");
        }
    }

    #[test]
    fn custom_recipes_supply_missing_top_level_and_nested_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let recipe = dir.path().join("custom.nix");
        std::fs::write(&recipe, CUSTOM_RECIPE).unwrap();
        let path = serde_json::to_string(&recipe).unwrap();
        let sha256 = vug::starlark::sha256(CUSTOM_RECIPE.as_bytes());
        let fixture = format!(
            r#"
let
  record = attr: version: {{
    inherit attr version;
    recipe = "recipes/custom.nix";
    recipe_path = {path};
    recipe_sha256 = "{sha256}";
    source = {{ url = "unused"; sha256 = "unused"; }};
    patches = [ ];
  }};
  package = attr: {{ inherit attr; outputs = [ "out" ]; }};
  request = {{
    overlay_packages = [
      (record [ "fresh" ] "top")
      (record [ "freshScope" "sub" "leaf" ] "nested")
      (record [ "scope" "leaf" ] "scoped")
    ];
    packages = {{
      fresh = package [ "fresh" ];
      nested = package [ "freshScope" "sub" "leaf" ];
      scoped = package [ "scope" "leaf" ];
    }};
  }};
  makeScope = attrs: attrs // {{
    overrideScope = overlay: makeScope (attrs // overlay {{ }} attrs);
  }};
  base = {{
    lib = {{
      attrByPath = path: default: set: builtins.foldl' (set: key: set.${{key}} or default) set path;
      toList = value: value;
    }};
    appendOverlays = overlays:
      let
        initial = {{ fetchurl = _: "fixture source"; scope = makeScope {{ }}; }};
        final = builtins.foldl' (prev: overlay: prev // overlay final prev) initial overlays;
      in final;
  }};
"#
        );
        let result = evaluate_fixture(&fixture, &format!("local?root={}", dir.path().display()));
        for (package, version) in [("fresh", "top"), ("nested", "nested"), ("scoped", "scoped")] {
            assert_eq!(result[package]["outputs"]["out"], version, "{result}");
        }
    }

    fn evaluate_fixture(fixture: &str, store: &str) -> Value {
        let (_, evaluator) = NIX_EXPRESSION.split_once("  lib = base.lib;").unwrap();
        let expr = format!("{fixture}  lib = base.lib;{evaluator}");
        let output = Command::new(tools::nix().unwrap())
            .args([
                "--extra-experimental-features",
                "nix-command",
                "eval",
                "--impure",
                "--store",
                store,
                "--json",
                "--expr",
                &expr,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[test]
    fn declared_plugins_are_validated_and_passed_to_the_abi_check() {
        let with = |plugins: Value| {
            let mut value = serde_json::to_value(declaration()).unwrap();
            value["packages"]["glibc"]["outputs"] = json!(["out", "lib"]);
            value["packages"]["glibc"]["plugins"] = plugins;
            Declaration::parse(value)
        };
        let plugin = json!([{"output": "lib", "path": "lib/gconv/UTF-16.so"}]);
        assert_eq!(
            with(plugin.clone()).unwrap().packages["glibc"]
                .plugins
                .len(),
            1
        );
        for bad in [
            json!([{"output": "dev", "path": "lib/x.so"}]),
            json!([{"output": "out", "path": "/nix/store/x.so"}]),
            json!([{"output": "out", "path": "lib/../x.so"}]),
            json!([{"output": "out", "path": "lib/x.so", "extra": 1}]),
            json!([{"output": "out", "path": "a"}, {"output": "out", "path": "a"}]),
        ] {
            assert!(with(bad).is_err());
        }
        let (_, mut lock) = run(&key(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = crate::environment::abi::Store {
            root: dir.path().to_owned(),
        };
        assert!(check_abi(&lock, &store).is_ok());
        let attribute = lock.attributes.get_mut("glibc").unwrap();
        attribute.outputs.insert(
            "lib".into(),
            crate::environment::lock::Output {
                store_path: B.into(),
            },
        );
        attribute.plugins = with(plugin).unwrap().packages["glibc"].plugins.clone();
        let error = check_abi(&lock, &store).unwrap_err();
        assert!(error.message.contains(&format!("{B}/lib/gconv/UTF-16.so")));
    }

    #[test]
    fn evaluation_request_carries_only_declared_inputs() {
        assert_eq!(
            request(&declaration(), &[]),
            json!({"rev": "0123456789abcdef0123456789abcdef01234567",
                   "system": "x86_64-linux", "allow_unfree": false,
                   "permitted_insecure": [],
                   "packages": {"glibc": {"attr": ["glibc"], "outputs": ["out"]}}})
        );
    }

    #[test]
    fn registry_files_rejects_committed_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let _ = overlay_registry(dir.path(), &["tool"]);
        std::os::unix::fs::symlink(
            "recipes/tool.nix",
            dir.path().join("packages/to/tool/linked.nix"),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        };
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "add symlink"]);
        let head = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let rev = String::from_utf8(head.stdout).unwrap().trim().to_owned();
        let err = registry_files(dir.path(), &rev).unwrap_err();
        assert_eq!(err.code, "INVALID_INPUT");
        assert_eq!(err.exit, 254);
    }

    #[test]
    fn request_file_supports_payloads_larger_than_linux_single_env_limit() {
        let dir = tempfile::tempdir().unwrap();
        let large_overlays: Vec<Value> = (0..1200)
            .map(|i| {
                json!({
                    "attr": [format!("pkg_{i:04}"), "nested_attribute_name_padding"],
                    "version": format!("1.0.{i}"),
                    "recipe": "nix-package",
                    "source": {"url": "https://example.org/archive.tar.gz", "sha256": "a".repeat(64)},
                    "patches": [],
                })
            })
            .collect();
        let req_file = write_request_file(&declaration(), &large_overlays).unwrap();
        let size = std::fs::metadata(req_file.path()).unwrap().len();
        assert!(size > 160 * 1024, "expected >160 KiB request, got {size}");

        let output = Command::new(tools::nix().unwrap())
            .args([
                "--extra-experimental-features",
                "nix-command",
                "eval",
                "--impure",
                "--store",
                &format!("local?root={}", dir.path().display()),
                "--json",
                "--expr",
                "builtins.length (builtins.fromJSON (builtins.readFile (builtins.getEnv \"VUG_LOCK_REQUEST_FILE\"))).overlay_packages",
            ])
            .env("VUG_LOCK_REQUEST_FILE", req_file.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let count: usize = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(count, 1200);
    }
}
