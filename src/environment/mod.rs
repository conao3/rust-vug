//! Declarative user environments: inputs, plans, generations and operations.

pub mod abi;
pub mod checked;
pub mod cli;
pub mod credentials;
pub mod fhs;
pub mod files;
pub mod host;
pub mod lock;
pub mod login;
pub mod manifest;
pub mod operation;
mod ownership;
pub mod plan;
pub mod record;
pub mod signal;
pub mod tools;
pub mod units;

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use vug::starlark::{Context, identifier};

pub use checked::{Checked, Inputs, evaluate};
pub use manifest::{Manifest, manifest, reserve};
pub use plan::{Plan, login_plan, switch_plan};

use lock::read_file;

pub type E = Failure;

#[derive(Debug)]
pub struct Failure {
    pub code: &'static str,
    pub exit: i32,
    pub message: String,
    pub detail: Value,
}

impl Failure {
    fn new(code: &'static str, exit: i32, message: impl ToString) -> Self {
        Self {
            code,
            exit,
            message: message.to_string(),
            detail: Value::Null,
        }
    }
    pub fn invalid(message: impl ToString) -> Self {
        Self::new("INVALID_INPUT", crate::version::failure_status(), message)
    }
    pub fn preconditions(message: impl ToString) -> Self {
        Self::new(
            "PRECONDITIONS_CHANGED",
            crate::version::failure_status(),
            message,
        )
    }
    pub fn io(message: impl ToString) -> Self {
        Self::new("IO_ERROR", crate::version::other_status(), message)
    }
    pub fn transport(message: impl ToString) -> Self {
        Self::new("TRANSPORT_ERROR", crate::version::other_status(), message)
    }
    pub fn unit_job(message: impl ToString) -> Self {
        Self::new("UNIT_JOB_FAILED", crate::version::other_status(), message)
    }
    pub fn missing(path: String) -> Self {
        let mut error = Self::new("CACHE_MISSING", crate::version::failure_status(), &path);
        error.detail = json!({ "store_path": path });
        error
    }
    /// A lock target that cannot be resolved, by its `record lock` classification.
    pub fn unresolved(classification: &'static str, target: &str) -> Self {
        let (code, exit) = match classification {
            "cache_missing" => ("CACHE_MISSING", crate::version::failure_status()),
            "unavailable_unknown" => ("UNRESOLVED", crate::version::other_status()),
            _ => ("UNRESOLVED", crate::version::failure_status()),
        };
        let mut error = Self::new(code, exit, format!("{classification}: {target}"));
        error.detail = json!({ "classification": classification, "target": target });
        error
    }
    pub fn collision(path: &str, owner: &str) -> Self {
        let mut error = Self::new(
            "OWNERSHIP_CONFLICT",
            crate::version::failure_status(),
            format!("{owner} owns {path}"),
        );
        error.detail = json!({ "path": path, "owner": owner });
        error
    }
    /// A generation file whose content no longer matches its manifest: the user
    /// owns the edit at `path` until it is moved elsewhere or discarded.
    pub fn edited(path: &str, generation_file: &Path) -> Self {
        let mut error = Self::new(
            "OWNERSHIP_CONFLICT",
            crate::version::failure_status(),
            format!(
                "{path} was edited in {}; copy the edit into the declaration, or remove the link to leave the edit behind",
                generation_file.display()
            ),
        );
        error.detail =
            json!({ "path": path, "owner": "edited", "generation_file": generation_file });
        error
    }
    pub fn json(&self) -> Value {
        json!({"schema_version": 1, "state": "aborted", "code": self.code, "result_exit_code": self.exit, "detail": self.detail})
    }
}

/// The directory a managed link's path is relative to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkRoot {
    #[default]
    Home,
    ConfigHome,
}

impl LinkRoot {
    pub fn is_home(&self) -> bool {
        *self == Self::Home
    }
}

const UNIT_DIR: &str = "systemd/user";

/// Where the systemd user manager reads managed units: `systemd/user` below
/// `$XDG_CONFIG_HOME`, relative to Home when the configuration directory is in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitDir {
    pub root: LinkRoot,
    pub path: String,
}

impl UnitDir {
    fn new(config: &Path, homes: &[&Path]) -> Result<Self, E> {
        let inside = |config: &Path| {
            homes
                .iter()
                .find_map(|home| config.strip_prefix(home).ok())
                .map(Path::to_owned)
        };
        let relative = inside(config).or_else(|| inside(&fs::canonicalize(config).ok()?));
        let Some(relative) = relative else {
            return Ok(Self {
                root: LinkRoot::ConfigHome,
                path: UNIT_DIR.into(),
            });
        };
        let path = relative
            .join(UNIT_DIR)
            .into_os_string()
            .into_string()
            .map_err(|_| Failure::invalid("XDG_CONFIG_HOME must be an absolute UTF-8 path"))?;
        if !vug::starlark::relative(&path) {
            return Err(Failure::invalid("XDG_CONFIG_HOME must be a plain path"));
        }
        Ok(Self {
            root: LinkRoot::Home,
            path,
        })
    }
}

pub struct Host {
    pub uid: u32,
    pub ctx: Context,
    pub home: PathBuf,
    pub config: PathBuf,
    pub units: UnitDir,
    pub state: PathBuf,
    pub store: PathBuf,
    pub trust: PathBuf,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct StoreState {
    directory: PathBuf,
    device: u64,
    inode: u64,
}

impl Host {
    pub fn local() -> Result<Self, E> {
        let (uid, ctx) = host::context()?;
        let home = host::xdg("HOME", Path::new("/"), "")?;
        if home == Path::new("/") {
            return Err(Failure::invalid("HOME must name the user's home directory"));
        }
        Self::with_paths(uid, ctx, home)
    }
    fn with_paths(uid: u32, ctx: Context, given: PathBuf) -> Result<Self, E> {
        let home = fs::canonicalize(&given).map_err(Failure::invalid)?;
        if home == Path::new("/") {
            return Err(Failure::invalid("HOME must name the user's home directory"));
        }
        let state = host::xdg("XDG_STATE_HOME", &home, ".local/state")?.join("vug");
        let store = host::xdg("XDG_DATA_HOME", &home, ".local/share")?.join("vug/nix-store");
        let config = host::xdg("XDG_CONFIG_HOME", &home, ".config")?;
        let trust = config.join("vug/trust.toml");
        let units = UnitDir::new(&config, &[&home, &given])?;
        files::private_dir(&state, uid, false)?;
        Ok(Self {
            uid,
            ctx,
            home,
            config,
            units,
            state,
            store,
            trust,
        })
    }
    pub fn root(&self, root: LinkRoot) -> &Path {
        match root {
            LinkRoot::Home => &self.home,
            LinkRoot::ConfigHome => &self.config,
        }
    }
    /// The directory managed unit paths are relative to.
    pub fn unit_root(&self) -> &Path {
        self.root(self.units.root)
    }
    /// The path of a managed unit relative to `unit_root`.
    pub fn unit_path(&self, name: &str) -> String {
        format!("{}/{name}", self.units.path)
    }
    pub fn unit_dir(&self) -> PathBuf {
        self.unit_root().join(&self.units.path)
    }
    pub fn unit_file(&self, name: &str) -> PathBuf {
        self.unit_dir().join(name)
    }
    pub fn initialize(&self) -> Result<(), E> {
        init_private(&self.state, self.uid)?;
        for p in ["profiles", "operations"] {
            files::private_dir(&self.state.join(p), self.uid, true)?;
        }
        Ok(())
    }
    pub fn exclusive(&self) -> Result<File, E> {
        self.initialize()?;
        let fd = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.state.join("operation.lock"))
            .map_err(Failure::io)?;
        if !fd.metadata().map_err(Failure::io)?.is_file() {
            return Err(Failure::invalid("invalid operation lock"));
        }
        fd.lock().map_err(Failure::io)?;
        Ok(fd)
    }
    pub fn profile(&self, id: &str) -> Result<PathBuf, E> {
        if !identifier(id) {
            return Err(Failure::invalid("invalid profile ID"));
        }
        Ok(self.state.join("profiles").join(id))
    }
    pub fn generation(&self, id: &str, n: u64) -> Result<PathBuf, E> {
        Ok(self.profile(id)?.join("generations").join(n.to_string()))
    }
    pub fn current(&self, id: &str) -> Result<Option<u64>, E> {
        match fs::read_link(self.profile(id)?.join("current")) {
            Ok(target) => {
                let n = target
                    .strip_prefix("generations")
                    .ok()
                    .and_then(|p| p.to_str())
                    .and_then(|n| n.parse::<u64>().ok());
                if let Some(n) =
                    n.filter(|n| *n > 0 && target == Path::new(&format!("generations/{n}")))
                {
                    Ok(Some(n))
                } else {
                    Err(Failure::invalid("invalid current generation link"))
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Failure::io(e)),
        }
    }
    pub fn init_store(&self) -> Result<(), E> {
        init_private(&self.store, self.uid)?;
        self.store_state(true)
    }
    pub fn check_store(&self) -> Result<bool, E> {
        if !files::private_dir(&self.store, self.uid, false)? {
            return Ok(false);
        }
        self.store_state(false)?;
        Ok(true)
    }
    fn store_state(&self, initialize: bool) -> Result<(), E> {
        let marker = self.store.join(".vug-state.json");
        let directory = fs::canonicalize(&self.state)
            .map_err(|_| Failure::invalid("the private store's state directory is unavailable"))?;
        let metadata = fs::metadata(&directory).map_err(Failure::io)?;
        let expected = StoreState {
            directory,
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        match fs::symlink_metadata(&marker) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound && initialize => {
                match fs::symlink_metadata(self.store.join(".vug-owned")) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(Failure::io(e)),
                    Ok(_) => {
                        return Err(Failure::invalid(
                            "the populated private store has no state binding",
                        ));
                    }
                }
                let mut file = tempfile::NamedTempFile::new_in(&self.store).map_err(Failure::io)?;
                serde_json::to_writer(&mut file, &expected).map_err(Failure::io)?;
                file.as_file().sync_all().map_err(Failure::io)?;
                match file.persist_noclobber(&marker) {
                    Ok(_) => File::open(&self.store)
                        .and_then(|dir| dir.sync_all())
                        .map_err(Failure::io)?,
                    Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(Failure::io(e)),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Failure::invalid("the private store has no state binding"));
            }
            Err(e) => return Err(Failure::io(e)),
        }
        let bound: StoreState =
            serde_json::from_str(&read_file(&marker, 16 * 1024).map_err(Failure::invalid)?)
                .map_err(Failure::invalid)?;
        if bound != expected {
            return Err(Failure::invalid(
                "the private store belongs to a different state directory",
            ));
        }
        Ok(())
    }
}

fn init_private(path: &Path, uid: u32) -> Result<(), E> {
    fs::create_dir_all(
        path.parent()
            .ok_or_else(|| Failure::invalid("missing XDG parent"))?,
    )
    .map_err(Failure::io)?;
    files::private_dir(path, uid, true)?;
    Ok(())
}

pub fn save_json(path: &Path, value: &impl Serialize) -> Result<(), E> {
    save(path, &serde_json::to_vec(value).map_err(Failure::io)?)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, E> {
    serde_json::from_str(&read_file(path, 32 * 1024 * 1024).map_err(Failure::invalid)?)
        .map_err(Failure::invalid)
}

pub fn save(path: &Path, data: &[u8]) -> Result<(), E> {
    save_mode(path, data, 0o600)
}

pub fn save_dotfile(path: &Path, data: &[u8], writable: bool) -> Result<(), E> {
    save_mode(path, data, if writable { 0o644 } else { 0o444 })
}

pub fn save_read_only(path: &Path, data: &[u8]) -> Result<(), E> {
    save_mode(path, data, 0o400)
}

fn save_mode(path: &Path, data: &[u8], mode: u32) -> Result<(), E> {
    let dir = path
        .parent()
        .ok_or_else(|| Failure::io("path has no parent"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(Failure::io)?;
    file.write_all(data).map_err(Failure::io)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(Failure::io)?;
    file.as_file().sync_all().map_err(Failure::io)?;
    file.persist(path).map_err(Failure::io)?;
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(Failure::io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_follow_the_configuration_directory() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        fs::create_dir(&home).unwrap();
        let link = dir.path().join("home-link");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let homes = [home.as_path(), link.as_path()];
        let inside = |config: &Path| UnitDir::new(config, &homes).unwrap();
        for (config, path) in [
            (home.join(".config"), ".config/systemd/user"),
            (link.join(".config"), ".config/systemd/user"),
            (home.join("etc/xdg"), "etc/xdg/systemd/user"),
            (home.clone(), "systemd/user"),
        ] {
            assert_eq!(
                inside(&config),
                UnitDir {
                    root: LinkRoot::Home,
                    path: path.into()
                }
            );
        }
        let outside = inside(&dir.path().join("config"));
        assert_eq!(outside.root, LinkRoot::ConfigHome);
        assert_eq!(outside.path, "systemd/user");
        assert!(UnitDir::new(&home.join("../config"), &homes).is_err());
    }
}
