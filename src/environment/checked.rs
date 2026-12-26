//! The evaluated declaration, its signed lock and its local inputs.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vug::declaration::{Declaration, DesktopEntry};
use vug::nix_cache::signed::Object;
use vug::starlark::{Context, read_beneath, sha256};

use super::lock::{Lock, Trust};
use super::{E, Failure, Host, files};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inputs {
    pub declaration: PathBuf,
    loaded_modules: Vec<PathBuf>,
    pub lock: PathBuf,
}

pub struct Checked {
    pub declaration: Declaration,
    pub lock: Lock,
    pub trust: Trust,
    pub objects: Vec<Object>,
    pub(super) inputs: Inputs,
    pub(super) hashes: BTreeMap<PathBuf, String>,
    pub data: BTreeMap<String, Vec<u8>>,
    pub file_data: BTreeMap<String, Vec<u8>>,
}

pub fn absolute(path: &Path) -> Result<PathBuf, E> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(Failure::invalid("invalid input path"));
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Ok(fs::canonicalize(parent)
        .map_err(Failure::invalid)?
        .join(name))
}

pub fn evaluate(
    path: &Path,
    context: &Context,
) -> Result<(Declaration, BTreeMap<PathBuf, String>), E> {
    let evaluation = crate::evaluate::declaration(path, context).map_err(Failure::invalid)?;
    Ok((
        Declaration::parse(evaluation.value).map_err(Failure::invalid)?,
        evaluation.modules,
    ))
}

impl Checked {
    pub fn load(host: &Host, path: &Path, lock: Option<&Path>) -> Result<Self, E> {
        let path = absolute(path)?;
        let (declaration, modules) = evaluate(&path, &host.ctx)?;
        Self::load_evaluated(host, path, lock, declaration, modules)
    }

    pub(super) fn load_evaluated(
        host: &Host,
        path: PathBuf,
        lock: Option<&Path>,
        declaration: Declaration,
        modules: BTreeMap<PathBuf, String>,
    ) -> Result<Self, E> {
        let lock_path = absolute(
            &lock
                .map(Path::to_path_buf)
                .unwrap_or_else(|| path.with_file_name("vug.lock")),
        )?;
        declaration
            .check_target(&host.ctx)
            .map_err(Failure::invalid)?;
        let trust = Trust::load(&host.trust, host.uid).map_err(Failure::invalid)?;
        let (mut lock, lock_file_hash) =
            Lock::load_with_hash(&lock_path).map_err(Failure::invalid)?;
        let objects = lock
            .validate(&declaration, &trust)
            .map_err(Failure::invalid)?;
        let root = path.parent().unwrap();
        let loaded_modules = modules
            .keys()
            .map(|p| root.join(p))
            .filter(|p| p != &path)
            .collect();
        let mut hashes = modules
            .into_iter()
            .map(|(p, h)| (root.join(p), h))
            .collect::<BTreeMap<_, _>>();
        remember_input_hash(&mut hashes, lock_path.clone(), lock_file_hash)?;
        let mut data = BTreeMap::new();
        let mut total = 0;
        for input in declaration
            .dotfiles
            .values()
            .filter_map(|f| f.source.as_ref())
            .chain(declaration.secrets.values().map(|s| &s.sops_file))
        {
            if data.contains_key(input) {
                continue;
            }
            let bytes =
                read_beneath(root, Path::new(input), 16 * 1024 * 1024).map_err(Failure::invalid)?;
            total += bytes.len();
            if total > 64 * 1024 * 1024 {
                return Err(Failure::invalid("total profile input size exceeds limit"));
            }
            remember_input_hash(&mut hashes, root.join(input), sha256(&bytes))?;
            data.insert(input.clone(), bytes);
        }
        let mut file_data = BTreeMap::new();
        let mut file_total = 0;
        for (path, file) in &declaration.dotfiles {
            let bytes = match file.generated().map_err(Failure::invalid)? {
                Some(generated) => {
                    check_managed_file_budget(&mut file_total, generated.len())?;
                    generated
                }
                None => {
                    let source = &data[file.source.as_ref().unwrap()];
                    check_managed_file_budget(&mut file_total, source.len())?;
                    source.clone()
                }
            };
            file_data.insert(path.clone(), bytes);
        }
        for (id, entry) in &declaration.desktop_entries {
            let bytes = files::desktop_entry(&host.state, entry)?;
            check_managed_file_budget(&mut file_total, bytes.len())?;
            file_data.insert(DesktopEntry::path(id), bytes);
        }
        Ok(Self {
            declaration,
            lock,
            trust,
            objects,
            inputs: Inputs {
                declaration: path,
                loaded_modules,
                lock: lock_path,
            },
            hashes,
            data,
            file_data,
        })
    }
}

fn remember_input_hash(
    hashes: &mut BTreeMap<PathBuf, String>,
    path: PathBuf,
    hash: String,
) -> Result<(), E> {
    if let Some(previous) = hashes.get(&path) {
        if previous != &hash {
            return Err(Failure::preconditions(format!(
                "profile input changed while reading: {}",
                path.display()
            )));
        }
    } else {
        hashes.insert(path, hash);
    }
    Ok(())
}

fn check_managed_file_budget(total: &mut usize, size: usize) -> Result<(), E> {
    *total = total
        .checked_add(size)
        .filter(|total| *total <= 64 * 1024 * 1024)
        .ok_or_else(|| Failure::invalid("managed file data exceeds total size limit"))?;
    Ok(())
}
