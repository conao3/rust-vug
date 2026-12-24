use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use url::Url;
use vug::nix_cache::{
    Limits, StorePath, parse_hash,
    signed::{self, Object, Origin},
};
use vug::starlark::{digest, identifier, lowercase_hex, relative, sha256};

use crate::declaration::{Backend, Declaration, check, set};

const OFFICIAL: &str = "https://cache.nixos.org";
const OFFICIAL_KEY: &str = "cache.nixos.org-1";
const OFFICIAL_PUBLIC: &str = "6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    pub schema_version: u32,
    pub lock_keys: BTreeMap<String, String>,
    pub substituters: BTreeMap<String, Substituter>,
    #[serde(default)]
    pub protected_units: Vec<String>,
    #[serde(default)]
    pub reserved_paths: Vec<String>,
    #[serde(default)]
    pub limits: LimitOverrides,
    #[serde(default)]
    pub sops_age_key_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Substituter {
    pub keys: BTreeMap<String, String>,
    pub profiles: Vec<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub authorization_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitOverrides {
    paths: Option<usize>,
    narinfo_bytes: Option<usize>,
    file_bytes: Option<u64>,
    nar_bytes: Option<u64>,
    total_file_bytes: Option<u64>,
    total_nar_bytes: Option<u64>,
}

pub fn read_file(path: &Path, limit: usize) -> Result<String, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    read_open(path, file, limit)
}

fn read_open(path: &Path, file: File, limit: usize) -> Result<String, String> {
    let mut text = String::new();
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err(format!("expected regular file: {}", path.display()));
    }
    file.take((limit + 1) as u64)
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() > limit {
        return Err(format!("size limit exceeded: {}", path.display()));
    }
    Ok(text)
}

pub fn open_owned(path: &Path, uid: u32, forbidden: u32, limit: usize) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("trust input must be an absolute path".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & forbidden != 0 {
        return Err(format!("wrong owner or permissions: {}", path.display()));
    }
    if meta.len() > limit as u64 {
        return Err(format!("size limit exceeded: {}", path.display()));
    }
    Ok(file)
}

fn read_owned(path: &Path, uid: u32, forbidden: u32, limit: usize) -> Result<String, String> {
    read_open(path, open_owned(path, uid, forbidden, limit)?, limit)
}

fn cache_url(value: &str) -> Result<Url, String> {
    let url = crate::registry::source_url(value)
        .filter(|u| u.scheme() == "https")
        .ok_or("invalid HTTPS cache URL")?;
    check(
        url.as_str().trim_end_matches('/') == value
            && !value.split('/').skip(3).any(str::is_empty)
            && !url.path().contains('%'),
        || "cache URL must use normalized authority/path without a trailing slash".into(),
    )?;
    Ok(url)
}

fn key_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Trust {
    pub fn load(path: &Path, uid: u32) -> Result<Self, String> {
        let mut trust: Self = toml::from_str(&read_owned(path, uid, 0o022, 256 * 1024)?)
            .map_err(|e| format!("invalid trust TOML ({}): {e}", path.display()))?;
        check(
            trust.schema_version == 1 && !trust.lock_keys.is_empty(),
            || "unsupported trust schema or missing lock keys".into(),
        )?;
        for (name, encoded) in &trust.lock_keys {
            check(key_name(name), || "invalid lock key name".into())?;
            signed::key(encoded)?;
        }
        for (name, origin) in &mut trust.substituters {
            cache_url(name)?;
            check(
                !origin.keys.is_empty()
                    && !origin.profiles.is_empty()
                    && origin.profiles.iter().all(|p| identifier(p))
                    && (origin.authorization_file.is_none() || origin.private),
                || "invalid substituter trust entry".into(),
            )?;
            set(&mut origin.profiles, "substituter profiles")?;
            for (name, encoded) in &origin.keys {
                check(key_name(name), || "invalid cache key name".into())?;
                signed::key(encoded)?;
            }
            if name == OFFICIAL {
                check(
                    !origin.private
                        && origin.keys.len() == 1
                        && origin
                            .keys
                            .get(OFFICIAL_KEY)
                            .is_some_and(|k| k == OFFICIAL_PUBLIC),
                    || "invalid official cache key policy".into(),
                )?;
            }
        }
        set(&mut trust.protected_units, "protected units")?;
        set(&mut trust.reserved_paths, "reserved paths")?;
        check(
            trust.reserved_paths.iter().all(|p| relative(p))
                && trust
                    .protected_units
                    .iter()
                    .all(|u| !u.is_empty() && !u.contains(['/', '\0', '\n', '\r'])),
            || "invalid reserved path or protected unit".into(),
        )?;
        check(
            trust
                .sops_age_key_file
                .as_ref()
                .is_none_or(|p| p.is_absolute()),
            || "SOPS key file must be absolute".into(),
        )?;
        let limits = trust.limits();
        check(
            limits.paths > 0
                && limits.paths <= 65_536
                && limits.narinfo_bytes > 0
                && limits.narinfo_bytes <= 1024 * 1024
                && limits.file_bytes > 0
                && limits.nar_bytes > 0
                && limits.total_file_bytes > 0
                && limits.total_nar_bytes > 0,
            || "invalid custom store limits".into(),
        )?;
        Ok(trust)
    }

    pub fn limits(&self) -> Limits {
        let defaults = Limits::default();
        Limits {
            paths: self.limits.paths.unwrap_or(defaults.paths),
            narinfo_bytes: self.limits.narinfo_bytes.unwrap_or(defaults.narinfo_bytes),
            file_bytes: self.limits.file_bytes.unwrap_or(defaults.file_bytes),
            nar_bytes: self.limits.nar_bytes.unwrap_or(defaults.nar_bytes),
            total_file_bytes: self
                .limits
                .total_file_bytes
                .unwrap_or(defaults.total_file_bytes),
            total_nar_bytes: self
                .limits
                .total_nar_bytes
                .unwrap_or(defaults.total_nar_bytes),
        }
    }

    fn allowed(&self, url: &str, profile: &str, backend: Backend) -> Result<&Substituter, String> {
        self.substituters
            .get(url)
            .filter(|s| {
                s.profiles.iter().any(|p| p == profile)
                    && (backend == Backend::VugOwned || !s.private)
            })
            .ok_or_else(|| "substituter is not permitted for this profile/backend".into())
    }

    pub fn origins(
        &self,
        hint: &str,
        profile: &str,
        backend: Backend,
        uid: u32,
    ) -> Result<Vec<Origin>, String> {
        if hint.is_empty() {
            return Ok(self
                .candidates(profile, backend, uid)?
                .into_iter()
                .map(|(_, origin)| origin)
                .collect());
        }
        let preferred = self.allowed(hint, profile, backend)?;
        let mut result = Vec::new();
        for (url, origin) in std::iter::once((hint, preferred)).chain(
            self.substituters
                .keys()
                .filter(|s| s.as_str() != hint)
                .filter_map(|url| {
                    self.allowed(url, profile, backend)
                        .ok()
                        .filter(|other| other.private == preferred.private)
                        .map(|origin| (url.as_str(), origin))
                }),
        ) {
            result.push(build_origin(url, origin, uid)?);
        }
        Ok(result)
    }

    /// Every substituter permitted for the profile and backend, in URL order.
    pub fn candidates(
        &self,
        profile: &str,
        backend: Backend,
        uid: u32,
    ) -> Result<Vec<(String, Origin)>, String> {
        self.substituters
            .iter()
            .filter(|(url, _)| self.allowed(url, profile, backend).is_ok())
            .map(|(url, origin)| Ok((url.clone(), build_origin(url, origin, uid)?)))
            .collect()
    }

    pub fn daemon_urls(&self, profile: &str) -> Vec<&str> {
        self.substituters
            .keys()
            .filter(|url| self.allowed(url, profile, Backend::NixDaemon).is_ok())
            .map(String::as_str)
            .collect()
    }
}

fn build_origin(url: &str, origin: &Substituter, uid: u32) -> Result<Origin, String> {
    let keys = origin
        .keys
        .iter()
        .map(|(name, data)| Ok((name.clone(), signed::key(data)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let authorization = origin
        .authorization_file
        .as_ref()
        .map(|path| {
            let value = read_owned(path, uid, 0o077, 16 * 1024)
                .map_err(|_| "cannot read cache authorization file".to_owned())?;
            let value = value.trim_end_matches('\n');
            if value.is_empty() || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                return Err("invalid cache authorization header file".to_owned());
            }
            Ok(value.to_owned())
        })
        .transpose()?;
    Ok(Origin::new(cache_url(url)?, keys, authorization))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    pub schema_version: u32,
    pub declaration_digest: String,
    pub lock_digest: String,
    pub lock_key_name: String,
    pub lock_signature: String,
    pub eval: Eval,
    #[serde(default)]
    pub attributes: BTreeMap<String, Attribute>,
    #[serde(default)]
    pub runtime: BTreeMap<String, Tool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fhs_profiles: BTreeMap<String, FhsProfile>,
    #[serde(default)]
    pub closure: BTreeMap<String, ClosureEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Eval {
    pub nixpkgs_rev: String,
    pub system: String,
    pub allow_unfree: bool,
    pub permitted_insecure: Vec<String>,
    pub overlays_digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attribute {
    pub attr: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<String>,
    pub outputs: BTreeMap<String, Output>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drv_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<crate::declaration::Plugin>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub store_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub store_path: String,
    pub executable: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drv_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FhsProfile {
    pub runtime_x86_64: Vec<FhsMapping>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FhsMapping {
    pub store_path: String,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureEntry {
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    #[serde(default)]
    pub substituter_hint: String,
    #[serde(default)]
    pub verified_key_name: String,
    #[serde(default)]
    pub nar_signature: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_build: bool,
}

impl Lock {
    pub fn load_with_hash(path: &Path) -> Result<(Self, String), String> {
        let contents = read_file(path, 32 * 1024 * 1024)?;
        let lock = toml::from_str(&contents)
            .map_err(|e| format!("invalid lock TOML ({}): {e}", path.display()))?;
        Ok((lock, sha256(contents.as_bytes())))
    }

    pub fn output(&self, package: &str, output: &str) -> &str {
        &self.attributes[package].outputs[output].store_path
    }

    /// Associate paths with a locked package output's derivation, preferring direct
    /// outputs, then the nearest covering output, with package/output order as a tie-break.
    pub fn derivations(&self) -> BTreeMap<&str, &str> {
        let mut queue = VecDeque::new();
        for attr in self.attributes.values() {
            if let Some(drv) = &attr.drv_path {
                queue.extend(
                    attr.outputs
                        .values()
                        .map(|out| (out.store_path.as_str(), drv.as_str())),
                );
            }
        }
        for tool in self.runtime.values() {
            if let Some(drv) = &tool.drv_path {
                queue.push_back((tool.store_path.as_str(), drv.as_str()));
            }
        }
        let mut paths = BTreeMap::new();
        while let Some((path, drv)) = queue.pop_front() {
            if let std::collections::btree_map::Entry::Vacant(entry) = paths.entry(path) {
                entry.insert(drv);
                if let Some(entry) = self.closure.get(path) {
                    queue.extend(entry.references.iter().map(|r| (r.as_str(), drv)));
                }
            }
        }
        paths
    }

    pub fn validate(
        &mut self,
        declaration: &Declaration,
        trust: &Trust,
    ) -> Result<Vec<Object>, String> {
        check(
            self.schema_version == 1
                && lowercase_hex(&self.lock_digest, 64)
                && self.declaration_digest == declaration.digest()?,
            || "lock declaration digest or schema mismatch".into(),
        )?;
        set(&mut self.eval.permitted_insecure, "lock permitted_insecure")?;
        check(
            self.eval.system == declaration.profile.system
                && self.eval.nixpkgs_rev == declaration.nixpkgs.rev
                && self.eval.allow_unfree == declaration.nixpkgs.allow_unfree
                && self.eval.permitted_insecure == declaration.nixpkgs.permitted_insecure
                && self.eval.overlays_digest == digest(&declaration.overlays)?,
            || "lock evaluation does not match declaration inputs".into(),
        )?;
        check(
            self.attributes.keys().eq(declaration.packages.keys())
                && self.fhs_profiles.keys().eq(declaration.fhs_profiles.keys()),
            || "lock attribute or FHS profile set differs from declaration".into(),
        )?;
        let mut roots = BTreeSet::new();
        for (id, attr) in &self.attributes {
            let package = &declaration.packages[id];
            check(
                attr.attr == package.attr
                    && attr.overlay == package.overlay
                    && attr.plugins == package.plugins
                    && attr.outputs.keys().eq(package.outputs.iter()),
                || format!("lock attribute does not match declaration: {id}"),
            )?;
            if let Some(drv) = &attr.drv_path {
                derivation_path(drv)?;
            }
            roots.extend(
                attr.outputs
                    .values()
                    .map(|output| output.store_path.as_str()),
            );
        }
        for (id, tool) in &self.runtime {
            check(identifier(id) && relative(&tool.executable), || {
                format!("invalid fixed runtime {id}")
            })?;
            if let Some(drv) = &tool.drv_path {
                derivation_path(drv)?;
            }
            roots.insert(&tool.store_path);
        }
        check(self.runtime.contains_key("vug"), || {
            "lock has no fixed vug runtime".into()
        })?;
        check(
            declaration.secrets.is_empty() || self.runtime.contains_key("sops"),
            || "lock has no fixed sops runtime".into(),
        )?;
        for (id, mappings) in &self.fhs_profiles {
            check(
                mappings.runtime_x86_64.len() == declaration.fhs_profiles[id].runtime_x86_64.len(),
                || format!("lock FHS profile {id} does not match declared mappings"),
            )?;
            for (actual, expected) in mappings
                .runtime_x86_64
                .iter()
                .zip(&declaration.fhs_profiles[id].runtime_x86_64)
            {
                check(
                    actual.store_path == self.output(&expected.package, &expected.output)
                        && actual.from == expected.from
                        && actual.to == expected.to,
                    || format!("lock FHS mapping mismatch: {id}"),
                )?;
            }
        }
        let limits = trust.limits();
        check(self.closure.len() <= limits.paths, || {
            "lock closure exceeds path limit".into()
        })?;
        let mut total = 0_u64;
        let mut objects = BTreeMap::new();
        for (path, entry) in &mut self.closure {
            let path: StorePath = store_path(path)?;
            check(
                parse_hash(&entry.nar_hash)? == entry.nar_hash
                    && entry.nar_size > 0
                    && entry.nar_size <= limits.nar_bytes
                    && entry.nar_size < (1 << 53),
                || format!("invalid NAR hash or size: {path}"),
            )?;
            total = total
                .checked_add(entry.nar_size)
                .filter(|n| *n <= limits.total_nar_bytes)
                .ok_or("closure exceeds total NAR limit")?;
            set(&mut entry.references, "closure references")?;
            let object = Object {
                path: path.clone(),
                nar_hash: entry.nar_hash.clone(),
                nar_size: entry.nar_size,
                references: entry
                    .references
                    .iter()
                    .map(|p| store_path(p))
                    .collect::<Result<_, _>>()?,
            };
            let unsigned = entry.substituter_hint.is_empty()
                && entry.verified_key_name.is_empty()
                && entry.nar_signature.is_empty();
            if !(entry.local_build && unsigned) {
                let origin = trust.allowed(
                    &entry.substituter_hint,
                    &declaration.profile.id,
                    declaration.profile.store_backend,
                )?;
                let raw_key = origin
                    .keys
                    .get(&entry.verified_key_name)
                    .ok_or("lock uses unauthorized NAR key")?;
                object.verify_signature(&signed::key(raw_key)?, &entry.nar_signature)?;
            }
            objects.insert(path, object);
        }
        let derivations = self.derivations();
        check(
            self.closure
                .iter()
                .all(|(path, entry)| !entry.local_build || derivations.contains_key(path.as_str())),
            || "local-build closure entries require a locked covering derivation".into(),
        )?;
        let sorted = reachable(
            roots
                .into_iter()
                .map(store_path)
                .collect::<Result<Vec<_>, _>>()?,
            objects,
        )?;
        let mut value = serde_json::to_value(&self).map_err(|e| e.to_string())?;
        let fields = value.as_object_mut().unwrap();
        fields.remove("lock_digest");
        fields.remove("lock_signature");
        check(digest(&value)? == self.lock_digest, || {
            "lock digest mismatch".into()
        })?;
        let lock_key: VerifyingKey = signed::key(
            trust
                .lock_keys
                .get(&self.lock_key_name)
                .ok_or("unknown lock key")?,
        )?;
        signed::verify(
            &lock_key,
            &self.lock_signature,
            format!("vug.lock/v1\n{}", self.lock_digest).as_bytes(),
        )?;
        Ok(sorted)
    }
}

pub fn derivation_path(path: &str) -> Result<StorePath, String> {
    check(path.ends_with(".drv"), || {
        "expected a Nix derivation path".into()
    })?;
    path.parse()
}

pub fn store_path(path: &str) -> Result<StorePath, String> {
    check(!path.ends_with(".drv"), || {
        "derivation paths are not allowed".into()
    })?;
    path.parse()
}

fn reachable(
    roots: Vec<StorePath>,
    objects: BTreeMap<StorePath, Object>,
) -> Result<Vec<Object>, String> {
    let mut sorted = Vec::new();
    let mut done = BTreeSet::new();
    let mut active = BTreeSet::new();
    // Use an explicit DFS stack: the accepted closure may be much deeper than the native stack.
    for root in roots {
        let mut visit = vec![(root, false)];
        while let Some((path, leaving)) = visit.pop() {
            if leaving {
                active.remove(&path);
                done.insert(path.clone());
                sorted.push(objects[&path].clone());
                continue;
            }
            if done.contains(&path) {
                continue;
            }
            check(active.insert(path.clone()), || {
                format!("cyclic NAR references at {path}")
            })?;
            let object = objects
                .get(&path)
                .ok_or_else(|| format!("missing closure entry {path}"))?;
            visit.push((path.clone(), true));
            visit.extend(
                object
                    .references
                    .iter()
                    .rev()
                    .filter(|r| *r != &path)
                    .cloned()
                    .map(|p| (p, false)),
            );
        }
    }
    check(done.len() == objects.len(), || {
        "lock has unreachable closure entries".into()
    })?;
    Ok(sorted)
}
