//! Retained generations: their manifests and reservations.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vug::declaration::{Declaration, DesktopEntry, RestartPolicy};
use vug::starlark::{identifier, read_beneath, sha256};

use super::lock::{Lock, read_file};
use super::login::{self, Pending};
use super::units::{self, ManagedUnit};
use super::{E, Failure, Host, Plan, files, save};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub declaration: Declaration,
    pub lock: Lock,
    pub files: BTreeMap<String, PathBuf>,
    pub(super) file_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) secret_hashes: BTreeMap<String, String>,
    pub units: BTreeMap<String, ManagedUnit>,
    #[serde(default)]
    pub deferred_units: BTreeMap<String, RestartPolicy>,
    #[serde(default)]
    pub pending_login: Option<Pending>,
    /// Files whose content or mode no longer matches `file_hashes`, with the
    /// SHA-256 of the present content when it is a plain readable file.
    #[serde(skip)]
    pub edited: BTreeMap<String, Option<String>>,
}

/// The SHA-256 of a generation file, or none when it is not a readable
/// nonexecutable regular file.
fn content_hash(generation: &Path, entry: &Path) -> Option<String> {
    let mode = fs::symlink_metadata(generation.join(entry)).ok()?.mode();
    if mode & 0o111 != 0 {
        return None;
    }
    read_beneath(generation, entry, 16 * 1024 * 1024)
        .ok()
        .map(|bytes| sha256(&bytes))
}

pub fn manifest(host: &Host, id: &str, n: u64) -> Result<Manifest, E> {
    let path = host.generation(id, n)?;
    if !files::private_dir(&path, host.uid, false)? {
        return Err(Failure::invalid("generation not found"));
    }
    // Generated text and structured data can expand when escaped into JSON.
    let contents =
        read_file(&path.join("manifest.json"), 192 * 1024 * 1024).map_err(Failure::invalid)?;
    let mut manifest: Manifest = serde_json::from_str(&contents).map_err(Failure::invalid)?;
    let expected_files = manifest
        .declaration
        .dotfiles
        .keys()
        .cloned()
        .chain(
            manifest
                .declaration
                .desktop_entries
                .keys()
                .map(|id| DesktopEntry::path(id)),
        )
        .collect::<BTreeSet<_>>();
    if !manifest.files.keys().eq(expected_files.iter())
        || !manifest.files.keys().eq(manifest.file_hashes.keys())
    {
        return Err(Failure::preconditions("generation file index changed"));
    }
    let mut edited = BTreeMap::new();
    for (name, file) in &manifest.files {
        let entry = Path::new("files").join(name);
        if *file != path.join(&entry) {
            return Err(Failure::preconditions("generation file index changed"));
        }
        let actual = content_hash(&path, &entry);
        if actual.as_ref() != manifest.file_hashes.get(name) {
            edited.insert(name.clone(), actual);
        }
    }
    manifest.edited = edited;
    if !manifest
        .secret_hashes
        .keys()
        .eq(manifest.declaration.secrets.keys())
    {
        return Err(Failure::preconditions(
            "encrypted generation input index changed",
        ));
    }
    for (id, expected) in &manifest.secret_hashes {
        let entry = Path::new("encrypted").join(format!("{id}.yaml"));
        if !identifier(id)
            || &sha256(
                &read_beneath(&path, &entry, 16 * 1024 * 1024).map_err(Failure::preconditions)?,
            ) != expected
        {
            return Err(Failure::preconditions("encrypted generation input changed"));
        }
    }
    for (name, unit) in &manifest.units {
        let dir = host.generation(id, unit.generation)?;
        let entry = Path::new("units").join(name);
        if !(vug::declaration::unit_name(name)
            || vug::declaration::timer_name(name)
            || *name == login::watcher_name(id))
            || unit.path != dir.join(&entry)
            || read_beneath(&dir, &entry, 16 * 1024 * 1024).map_err(Failure::preconditions)?
                != unit.config.as_bytes()
        {
            return Err(Failure::preconditions(format!(
                "managed unit definition changed: {name}"
            )));
        }
        if let Some(support) = &unit.credential_unit {
            let entry = Path::new("units").join(&support.name);
            if support.name != units::credential_unit_name(id, name)
                || support.path != dir.join(&entry)
                || read_beneath(&dir, &entry, 1024 * 1024).map_err(Failure::preconditions)?
                    != support.config.as_bytes()
            {
                return Err(Failure::preconditions(
                    "credential preparation unit changed",
                ));
            }
        }
    }
    Ok(manifest)
}

pub fn next_generation(host: &Host, id: &str) -> Result<u64, E> {
    let path = host.profile(id)?.join("last-generation");
    let max = match fs::read_to_string(&path) {
        Ok(text) => text.trim().parse::<u64>().map_err(Failure::io)?,
        Err(e) if e.kind() == ErrorKind::NotFound => 0,
        Err(e) => return Err(Failure::io(e)),
    };
    max.checked_add(1)
        .ok_or_else(|| Failure::io("generation number exhausted"))
}

pub fn reserve(host: &Host, plan: &Plan) -> Result<PathBuf, E> {
    let id = plan.id();
    let path = host.profile(id)?;
    files::private_dir(&path, host.uid, true)?;
    files::private_dir(&path.join("generations"), host.uid, true)?;
    let target = host.generation(id, plan.fixed.to_generation)?;
    if plan.fixed.forward {
        if plan.fixed.to_generation != next_generation(host, id)? || target.exists() {
            return Err(Failure::preconditions("generation reservation is stale"));
        }
        save(
            &path.join("last-generation"),
            plan.fixed.to_generation.to_string().as_bytes(),
        )?;
        files::private_dir(&target, host.uid, true)?;
        files::private_dir(&target.join("roots"), host.uid, true)?;
    }
    Ok(target)
}
