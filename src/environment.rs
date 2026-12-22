use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use vug::declaration::{Backend, Declaration, DesktopEntry, Kind, RestartPolicy, overlaps};
use vug::nix_cache::{StorePath, signed::Object};
use vug::starlark::{Context, digest, identifier, read_beneath, sha256};

use crate::environment_files::{self as files, Leaf, Snapshot};
use crate::environment_host::{self as host, Acquisition};
use crate::environment_lock::{Lock, Trust, read_file};
use crate::environment_login::{self as login, Pending, Session};
use crate::environment_units::{self as units, ManagedUnit, UnitPlan};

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
    pub fn json(&self) -> Value {
        json!({"schema_version": 1, "state": "aborted", "code": self.code, "result_exit_code": self.exit, "detail": self.detail})
    }
}

pub struct Host {
    pub uid: u32,
    pub ctx: Context,
    pub home: PathBuf,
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
    fn with_paths(uid: u32, ctx: Context, home: PathBuf) -> Result<Self, E> {
        let home = fs::canonicalize(&home).map_err(Failure::invalid)?;
        if home == Path::new("/") {
            return Err(Failure::invalid("HOME must name the user's home directory"));
        }
        let state = host::xdg("XDG_STATE_HOME", &home, ".local/state")?.join("vug");
        let store = host::xdg("XDG_DATA_HOME", &home, ".local/share")?.join("vug/nix-store");
        let trust = host::xdg("XDG_CONFIG_HOME", &home, ".config")?.join("vug/trust.toml");
        files::private_dir(&state, uid, false)?;
        Ok(Self {
            uid,
            ctx,
            home,
            state,
            store,
            trust,
        })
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
    inputs: Inputs,
    hashes: BTreeMap<PathBuf, String>,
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

    fn load_evaluated(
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    schema_version: u32,
    pub kind: String,
    pub plan_id: String,
    state: String,
    code: Option<String>,
    pub fixed: Fixed,
    estimates: Value,
    pub os_observation: Value,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixed {
    profile: ProfileIdentity,
    inputs: Inputs,
    declaration_digest: String,
    lock_digest: String,
    host_policy_digest: String,
    pub from_generation: Option<u64>,
    pub to_generation: u64,
    pub forward: bool,
    pub allow_protected: BTreeSet<String>,
    outputs: Vec<Output>,
    pub files: Vec<FilePlan>,
    pub units: Vec<UnitPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_current: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub acquisition: BTreeMap<String, Acquisition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<Session>,
    preconditions_scope: Scope,
    preconditions: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileIdentity {
    host: String,
    uid: u32,
    id: String,
    kind: Kind,
    backend: Backend,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    package: String,
    output: String,
    store_path: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    files: Vec<String>,
    units: Vec<String>,
    reserved_generation: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePlan {
    pub path: String,
    owner: String,
    action: String,
    pub before: Snapshot,
    pub after: Leaf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub declaration: Declaration,
    pub lock: Lock,
    pub files: BTreeMap<String, PathBuf>,
    file_hashes: BTreeMap<String, String>,
    #[serde(default)]
    secret_hashes: BTreeMap<String, String>,
    pub units: BTreeMap<String, ManagedUnit>,
    #[serde(default)]
    pub deferred_units: BTreeMap<String, RestartPolicy>,
    #[serde(default)]
    pub pending_login: Option<Pending>,
}

impl Plan {
    pub fn stable_target(&self) -> Leaf {
        Leaf::Symlink(Path::new("profiles").join(self.id()).join("current"))
    }

    pub fn id(&self) -> &str {
        &self.fixed.profile.id
    }
    pub fn ensure_ready(&self) -> Result<(), E> {
        let blocked = self
            .fixed
            .acquisition
            .iter()
            .filter_map(|(path, a)| match a {
                Acquisition::Blocked { reason } => Some((path, reason)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        if !blocked.is_empty() {
            let mut failure = Failure::invalid("plan has blocked store paths");
            failure.detail = json!({"blocked": blocked});
            return Err(failure);
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, E> {
        let plan: Self = read_json(path)?;
        if plan.schema_version != 1
            || match plan.ensure_ready() {
                Ok(()) => plan.state != "ready" || plan.code.is_some(),
                Err(_) => {
                    plan.state != "blocked" || plan.code.as_deref() != Some("ACQUISITION_BLOCKED")
                }
            }
            || plan.fixed.to_generation == 0
            || (plan.fixed.login.is_some()
                && (!plan.fixed.forward || !plan.fixed.allow_protected.is_empty()))
            || !matches!(
                (plan.kind.as_str(), plan.fixed.forward),
                ("apply", true) | ("rollback", false)
            )
            || digest(&plan.fixed).map_err(Failure::invalid)? != plan.plan_id
        {
            return Err(Failure::invalid("invalid saved plan"));
        }
        Ok(plan)
    }
    pub fn check_host(&self, host: &Host) -> Result<(), E> {
        if self.fixed.profile.host != host.ctx.host || self.fixed.profile.uid != host.uid {
            return Err(Failure::invalid(
                "plan does not apply to the local host and UID",
            ));
        }
        host.profile(self.id())?;
        Ok(())
    }
    pub fn reload(&self, host: &Host, reserved: bool) -> Result<(Self, Checked, Manifest), E> {
        self.check_host(host)?;
        self.ensure_ready()?;
        let checked = Checked::load(
            host,
            &self.fixed.inputs.declaration,
            Some(&self.fixed.inputs.lock),
        )?;
        let rollback = (!self.fixed.forward).then_some(self.fixed.to_generation);
        if let Some(session) = &self.fixed.login {
            login::revalidate(host, session)?;
        }
        let (current, manifest) = make_plan(
            host,
            &checked,
            rollback,
            self.fixed.allow_protected.clone(),
            reserved.then_some(self.fixed.to_generation),
            self.fixed.login.as_ref(),
            Some(&self.fixed.acquisition),
        )?;
        if current.plan_id != self.plan_id || current.fixed != self.fixed {
            return Err(Failure::preconditions(
                "saved plan no longer matches current inputs and state",
            ));
        }
        Ok((current, checked, manifest))
    }
}

pub fn plan(
    host: &Host,
    path: &Path,
    lock: Option<&Path>,
    rollback: Option<u64>,
    allow: Vec<String>,
) -> Result<Plan, E> {
    let checked = Checked::load(host, path, lock)?;
    let len = allow.len();
    let allow: BTreeSet<_> = allow.into_iter().collect();
    if len != allow.len() {
        return Err(Failure::invalid("duplicate protected-unit override"));
    }
    Ok(make_plan(host, &checked, rollback, allow, None, None, None)?.0)
}

pub fn switch_plan(
    host: &Host,
    path: &Path,
    lock: Option<&Path>,
    allow: &[String],
    cli_candidate: Option<StorePath>,
) -> Result<(Plan, Option<StorePath>, BTreeSet<String>), E> {
    let path = absolute(path)?;
    let (declaration, modules) = evaluate(&path, &host.ctx)?;
    let declared_candidate = declaration
        .os
        .as_ref()
        .map(|os| os.candidate.parse::<StorePath>())
        .transpose()
        .map_err(Failure::invalid)?;
    if let (Some(cli), Some(declared)) = (&cli_candidate, &declared_candidate)
        && cli != declared
    {
        return Err(Failure::invalid(format!(
            "--os-candidate {cli} conflicts with os.candidate {declared}"
        )));
    }
    let candidate = cli_candidate.or(declared_candidate);
    let checked = Checked::load_evaluated(host, path, lock, declaration, modules)?;
    let profile = &checked.declaration.profile.id;
    let current = host
        .current(profile)?
        .map(|n| manifest(host, profile, n))
        .transpose()?;
    let distinct = allow.iter().collect::<BTreeSet<_>>();
    if distinct.len() != allow.len() {
        return Err(Failure::invalid("duplicate protected-unit override"));
    }
    let home_allow = allow
        .iter()
        .filter(|name| {
            checked.declaration.units.contains_key(*name)
                || checked.declaration.timers.contains_key(*name)
                || current
                    .as_ref()
                    .is_some_and(|m| m.units.contains_key(*name))
        })
        .cloned()
        .collect();
    let (plan, _) = make_plan(host, &checked, None, home_allow, None, None, None)?;
    let mut guarded: BTreeSet<_> = checked.trust.protected_units.into_iter().collect();
    guarded.insert("tmux-server.service".into());
    Ok((plan, candidate, guarded))
}

pub fn login_plan(host: &Host, pending: &Pending, session: &Session) -> Result<Plan, E> {
    let checked = Checked::load(
        host,
        &pending.inputs.declaration,
        Some(&pending.inputs.lock),
    )?;
    Ok(make_plan(
        host,
        &checked,
        None,
        BTreeSet::new(),
        None,
        Some(session),
        None,
    )?
    .0)
}

fn make_plan(
    host: &Host,
    checked: &Checked,
    rollback: Option<u64>,
    allow: BTreeSet<String>,
    reservation: Option<u64>,
    session: Option<&Session>,
    acquisition: Option<&BTreeMap<String, Acquisition>>,
) -> Result<(Plan, Manifest), E> {
    let profile = &checked.declaration.profile;
    let id = &profile.id;
    let from = host.current(id)?;
    let old = from.map(|n| manifest(host, id, n)).transpose()?;
    let to = match rollback.or(reservation) {
        Some(n) => n,
        None => next_generation(host, id)?,
    };
    if from == Some(to) {
        return Err(Failure::invalid("target is already active"));
    }
    let generating = rollback.is_none();
    let dir = host.generation(id, to)?;
    let (mut target, mut built, objects) = if generating {
        (
            Manifest {
                declaration: checked.declaration.clone(),
                lock: checked.lock.clone(),
                files: checked
                    .file_data
                    .keys()
                    .map(|k| (k.clone(), dir.join("files").join(k)))
                    .collect(),
                file_hashes: checked
                    .file_data
                    .iter()
                    .map(|(k, f)| (k.clone(), sha256(f)))
                    .collect(),
                secret_hashes: checked
                    .declaration
                    .secrets
                    .iter()
                    .map(|(id, secret)| (id.clone(), sha256(&checked.data[&secret.sops_file])))
                    .collect(),
                units: BTreeMap::new(),
                deferred_units: BTreeMap::new(),
                pending_login: None,
            },
            units::build(host, checked, to)?,
            checked.objects.clone(),
        )
    } else {
        let target = manifest(host, id, to)?;
        target
            .declaration
            .check_target(&host.ctx)
            .map_err(Failure::invalid)?;
        if target.declaration.profile != *profile {
            return Err(Failure::invalid(
                "rollback generation uses a different profile",
            ));
        }
        let mut locked = target.lock.clone();
        let objects = locked
            .validate(&target.declaration, &checked.trust)
            .map_err(Failure::invalid)?;
        let built = target.units.clone();
        (target, built, objects)
    };
    let watcher = login::watcher_name(id);
    let mut promote = BTreeSet::new();
    let input_digest = digest(&(&checked.hashes, &checked.trust)).map_err(Failure::invalid)?;
    if let Some(session) = session {
        let old = old
            .as_ref()
            .ok_or_else(|| Failure::preconditions("no active generation"))?;
        let pending = old
            .pending_login
            .as_ref()
            .filter(|p| {
                p.inputs == checked.inputs && p.input_digest == input_digest && p.accepts(session)
            })
            .ok_or_else(|| Failure::preconditions("deferred inputs or login changed"))?;
        promote.clone_from(&pending.names);
        let desired = built;
        built = old.units.clone();
        for name in &promote {
            if let Some(unit) = desired.get(name) {
                built.insert(name.clone(), unit.clone());
            } else {
                built.remove(name);
            }
        }
        target.deferred_units = old
            .deferred_units
            .iter()
            .filter(|(name, _)| !promote.contains(*name))
            .map(|(name, policy)| (name.clone(), *policy))
            .collect();
    } else if generating
        && (old.as_ref().is_some_and(|m| m.units.contains_key(&watcher))
            || built
                .values()
                .chain(old.iter().flat_map(|m| m.units.values()))
                .any(|unit| unit.policy == RestartPolicy::NextLogin))
    {
        built.insert(watcher.clone(), login::watcher(host, checked, to)?);
    }
    let stable_current = if profile.kind == Kind::Home {
        let before = if files::private_dir(&host.state, host.uid, false)? {
            files::snapshot(&host.state, "current")?
        } else {
            Snapshot {
                parents: vec![],
                missing_parents: 0,
                leaf: Leaf::Missing,
                backup: false,
            }
        };
        let owned = match &before.leaf {
            Leaf::Missing => true,
            Leaf::Symlink(link) => {
                let profile = link
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|id| id.to_str());
                profile.is_some_and(|id| {
                    identifier(id) && *link == Path::new("profiles").join(id).join("current")
                })
            }
            _ => false,
        };
        if before.backup || !owned {
            return Err(Failure::collision("current", "unmanaged"));
        }
        Some(Snapshot {
            parents: vec![],
            missing_parents: 0,
            ..before
        })
    } else {
        None
    };
    let mut file_plans = vec![];
    let old_files = old.as_ref().map(|m| &m.files);
    let keys = old_files
        .into_iter()
        .flat_map(|f| f.keys())
        .chain(target.files.keys())
        .collect::<BTreeSet<_>>();
    for key in keys {
        let prior = old_files.and_then(|f| f.get(key)).map(PathBuf::as_path);
        let next = target.files.get(key);
        let path = key.as_str();
        if checked
            .trust
            .reserved_paths
            .iter()
            .any(|p| overlaps(p, path))
            || [
                host.state.as_path(),
                host.store.as_path(),
                host.trust.as_path(),
            ]
            .iter()
            .filter_map(|p| p.strip_prefix(&host.home).ok()?.to_str())
            .any(|p| overlaps(p, path))
            || home_manager_owns(host, path)?
        {
            return Err(Failure::collision(path, "home-manager/reserved"));
        }
        let before = files::snapshot(&host.home, path)?;
        if before.backup {
            return Err(Failure::collision(&format!("{path}.backup"), "unmanaged"));
        }
        let owner = before.leaf.owner(prior);
        if (prior.is_some() && owner != "vug") || !matches!(owner, "unowned" | "vug") {
            return Err(Failure::collision(path, owner));
        }
        let after = next.map_or(Leaf::Missing, |p| Leaf::Symlink(p.clone()));
        let action = if before.leaf == after {
            "none"
        } else if after == Leaf::Missing {
            "remove"
        } else if before.leaf == Leaf::Missing {
            "create"
        } else {
            "replace"
        };
        file_plans.push(FilePlan {
            path: path.to_owned(),
            owner: "vug".into(),
            before,
            after,
            action: action.into(),
        });
    }
    let dotfiles_changed = old.as_ref().is_some_and(|previous| {
        let keys = previous
            .declaration
            .dotfiles
            .keys()
            .chain(target.declaration.dotfiles.keys());
        keys.into_iter()
            .any(|path| previous.file_hashes.get(path) != target.file_hashes.get(path))
    });
    let (unit_plans, active, seen) = units::plan(
        host,
        &checked.trust,
        old.as_ref(),
        built,
        &allow,
        &promote,
        (!generating, dotfiles_changed),
    )?;
    target.units = active;
    if generating && session.is_none() {
        target.deferred_units = unit_plans
            .iter()
            .filter_map(|u| u.deferred_policy.map(|p| (u.name.clone(), p)))
            .collect();
        let names = unit_plans
            .iter()
            .filter(|u| !u.protected && u.deferred_policy == Some(RestartPolicy::NextLogin))
            .map(|u| u.name.clone())
            .collect::<BTreeSet<_>>();
        if !names.is_empty() {
            target.pending_login = Some(Pending {
                names,
                inputs: checked.inputs.clone(),
                input_digest,
                enqueued: None,
            });
        }
    }
    let empty = BTreeMap::new();
    let old_units = old.as_ref().map_or(&empty, |m| &m.units);
    for name in old_units
        .keys()
        .chain(target.units.keys())
        .collect::<BTreeSet<_>>()
    {
        let path = if *name == watcher {
            login::want_path(id)
        } else if vug::declaration::timer_name(name) {
            units::unit_path(&format!("timers.target.wants/{name}"))
        } else {
            continue;
        };
        let leaf = |managed: &BTreeMap<String, ManagedUnit>| {
            if managed
                .get(name)
                .is_some_and(|u| u.timer.as_ref().is_none_or(|t| t.enabled))
            {
                Leaf::Symlink(PathBuf::from("..").join(name))
            } else {
                Leaf::Missing
            }
        };
        let before = files::snapshot(&host.home, &path)?;
        if before.backup || before.leaf != leaf(old_units) {
            return Err(Failure::collision(&path, before.leaf.owner(None)));
        }
        let after = leaf(&target.units);
        file_plans.push(FilePlan {
            path,
            owner: "vug".into(),
            action: if before.leaf == after {
                "none"
            } else if after == Leaf::Missing {
                "remove"
            } else {
                "create"
            }
            .into(),
            before,
            after,
        });
    }
    let outputs = target
        .lock
        .attributes
        .iter()
        .flat_map(|(package, attr)| {
            attr.outputs.iter().map(move |(output, path)| Output {
                package: package.clone(),
                output: output.clone(),
                store_path: path.store_path.clone(),
            })
        })
        .collect();
    let scope = Scope {
        files: file_plans.iter().map(|f| f.path.clone()).collect(),
        units: seen.keys().cloned().collect(),
        reserved_generation: to,
    };
    let preconditions = digest(&json!({
        "from_generation": from, "reserved_generation": to, "input_hashes": checked.hashes,
        "files": file_plans, "units": seen,
    }))
    .map_err(Failure::invalid)?;
    let acquisition = if let Some(saved) = acquisition {
        let derivations = target.lock.derivations();
        if !saved.keys().eq(target.lock.closure.keys())
            || saved.iter().any(|(path, value)| match value {
                Acquisition::LocalBuild { drv_path } => {
                    profile.store_backend != Backend::NixDaemon
                        || derivations.get(path.as_str()).copied() != Some(drv_path.as_str())
                }
                Acquisition::Blocked { .. } => true,
                _ => false,
            })
        {
            return Err(Failure::preconditions(
                "saved acquisition does not match the locked closure",
            ));
        }
        saved.clone()
    } else {
        host::plan_acquisition(host, profile, &target.lock, &checked.trust, &objects)?
    };
    let blocked = acquisition
        .values()
        .any(|a| matches!(a, Acquisition::Blocked { .. }));
    let fixed = Fixed {
        profile: ProfileIdentity {
            host: host.ctx.host.clone(),
            uid: host.uid,
            id: id.clone(),
            kind: profile.kind,
            backend: profile.store_backend,
        },
        inputs: checked.inputs.clone(),
        declaration_digest: target.declaration.digest().map_err(Failure::invalid)?,
        lock_digest: target.lock.lock_digest.clone(),
        host_policy_digest: digest(&checked.trust).map_err(Failure::invalid)?,
        from_generation: from,
        to_generation: to,
        forward: generating,
        allow_protected: allow,
        outputs,
        files: file_plans,
        units: unit_plans,
        stable_current,
        acquisition,
        login: session.cloned(),
        preconditions_scope: scope,
        preconditions,
    };
    let plan_id = digest(&fixed).map_err(Failure::invalid)?;
    let missing = fixed
        .acquisition
        .values()
        .filter(|a| !matches!(a, Acquisition::LocalPresent))
        .count();
    let estimates = json!({"observed_at": host::utc(), "substituters": checked.trust.substituters.keys().collect::<Vec<_>>(),
        "compressed_bytes": null, "missing_paths": missing,
        "units": fixed.units.iter().map(|u| json!({"name":u.name, "active_state":u.active_state})).collect::<Vec<_>>()});
    Ok((
        Plan {
            schema_version: 1,
            kind: if generating { "apply" } else { "rollback" }.into(),
            state: if blocked { "blocked" } else { "ready" }.into(),
            code: blocked.then(|| "ACQUISITION_BLOCKED".into()),
            plan_id,
            fixed,
            estimates,
            os_observation: Value::Null,
            warnings: target.declaration.warnings.clone(),
        },
        target,
    ))
}

fn home_manager_owns(host: &Host, path: &str) -> Result<bool, E> {
    let profile = host.home.join(".local/state/nix/profiles/home-manager");
    let mut bases = vec![profile.join("home-files")];
    let service = format!("/etc/systemd/system/home-manager-{}.service", host.ctx.user);
    let mut units = vec![PathBuf::from(&service)];
    units.extend(entries(Path::new(&format!("{service}.d")))?);
    for dir in user_unit_dirs(
        &host.home,
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("XDG_DATA_DIRS"),
    ) {
        units.extend(drop_ins(&dir)?);
    }
    for unit in units {
        bases.extend(activation_generations(&unit)?);
    }
    placed(&bases, path)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>, E> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| Ok(entry.map_err(Failure::io)?.path()))
            .collect(),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(vec![])
        }
        Err(error) => Err(Failure::io(error)),
    }
}

/// The user unit directories that can hold Home Manager drop-ins: the user's
/// configuration, `/etc/systemd/user`, and `systemd/user` under the user's
/// data directory and each `$XDG_DATA_DIRS` entry (as upstream Home Manager's
/// `startAsUserService` places them).
fn user_unit_dirs(
    home: &Path,
    data_home: Option<std::ffi::OsString>,
    data_dirs: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let data_home = data_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    let data_dirs = data_dirs
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    [
        home.join(".config/systemd/user"),
        PathBuf::from("/etc/systemd/user"),
        data_home.join("systemd/user"),
    ]
    .into_iter()
    .chain(
        std::env::split_paths(&data_dirs)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("systemd/user")),
    )
    .collect()
}

/// The files in each `*.d` drop-in directory of a systemd unit directory.
fn drop_ins(units: &Path) -> Result<Vec<PathBuf>, E> {
    let mut files = vec![];
    for dir in entries(units)? {
        if dir.extension().is_some_and(|e| e == "d") && dir.is_dir() {
            files.extend(entries(&dir)?);
        }
    }
    Ok(files)
}

/// Whether any base places `path` or one of its ancestor directories or links.
fn placed(bases: &[PathBuf], path: &str) -> Result<bool, E> {
    let relative = Path::new(path);
    for base in bases {
        for owned in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            match fs::symlink_metadata(base.join(owned)) {
                // A real directory above `path` only groups entries; a link or file owns the subtree.
                Ok(m) if owned == relative || !m.is_dir() => return Ok(true),
                Ok(_) => (),
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(error) => return Err(Failure::io(error)),
            }
        }
    }
    Ok(false)
}

/// The `home-files` of every Home Manager generation a unit file or drop-in
/// activates: an `<generation>/activate` command, a generation passed to the
/// upstream NixOS `hm-setup-env` wrapper, or one named inside a store script
/// the unit runs.
fn activation_generations(unit: &Path) -> Result<Vec<PathBuf>, E> {
    // A drop-in linked from Home Manager's files is owned by the generation
    // its link targets name, whatever the file says.
    let mut bases = vec![];
    let mut link = unit.to_owned();
    for _ in 0..40 {
        let Ok(target) = fs::read_link(&link) else {
            break;
        };
        link = link.parent().unwrap_or(Path::new("/")).join(target);
        bases.extend(generations_in(&link.to_string_lossy()));
    }
    if let Ok(real) = fs::canonicalize(unit) {
        bases.extend(generations_in(&real.to_string_lossy()));
    }
    let Some(text) = read_small(unit)? else {
        bases.sort();
        bases.dedup();
        return Ok(bases);
    };
    bases.extend(generations_in(&text));
    for script in store_tokens(&text) {
        let script = Path::new(script);
        if script.is_file()
            && let Some(text) = read_small(script)?
        {
            bases.extend(generations_in(&text));
        }
    }
    bases.sort();
    bases.dedup();
    Ok(bases)
}

fn read_small(path: &Path) -> Result<Option<String>, E> {
    match fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= 1 << 20 => (),
        Ok(_) => return Ok(None),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(Failure::io(error)),
    }
    match fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::io(error)),
    }
}

fn store_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| {
        c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '=' | ';' | '(' | ')' | '$' | '{' | '}')
    })
    .filter(|token| token.starts_with("/nix/store/"))
}

fn generations_in(text: &str) -> Vec<PathBuf> {
    store_tokens(text)
        .filter_map(|token| {
            let object = token.splitn(5, '/').take(4).collect::<Vec<_>>().join("/");
            if let Some(generation) = token.strip_suffix("/activate") {
                Some(Path::new(generation).join("home-files"))
            } else if object.ends_with("-home-manager-generation") {
                Some(Path::new(&object).join("home-files"))
            } else if object.ends_with("-home-manager-files") {
                Some(PathBuf::from(object))
            } else {
                None
            }
        })
        .collect()
}

pub fn manifest(host: &Host, id: &str, n: u64) -> Result<Manifest, E> {
    let path = host.generation(id, n)?;
    if !files::private_dir(&path, host.uid, false)? {
        return Err(Failure::invalid("generation not found"));
    }
    // Generated text and structured data can expand when escaped into JSON.
    let contents =
        read_file(&path.join("manifest.json"), 192 * 1024 * 1024).map_err(Failure::invalid)?;
    let manifest: Manifest = serde_json::from_str(&contents).map_err(Failure::invalid)?;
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
    for (name, file) in &manifest.files {
        let entry = Path::new("files").join(name);
        if *file != path.join(&entry)
            || !expected_files.contains(name)
            || fs::symlink_metadata(file)
                .map_err(Failure::preconditions)?
                .mode()
                & 0o111
                != 0
            || manifest.file_hashes.get(name)
                != Some(&sha256(
                    &read_beneath(&path, &entry, 16 * 1024 * 1024)
                        .map_err(Failure::preconditions)?,
                ))
        {
            return Err(Failure::preconditions(format!(
                "managed generation file changed: {name}"
            )));
        }
    }
    if !manifest.files.keys().eq(expected_files.iter())
        || !manifest.files.keys().eq(manifest.file_hashes.keys())
    {
        return Err(Failure::preconditions("generation file index changed"));
    }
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
mod ownership_tests {
    use super::{activation_generations, drop_ins, generations_in, placed, user_unit_dirs};
    use std::fs;
    use std::path::Path;

    #[test]
    fn home_manager_owns_ancestors_and_drop_in_generations() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("home-files");
        fs::create_dir_all(files.join(".config")).unwrap();
        std::os::unix::fs::symlink("/nix/store/x-nvim", files.join(".config/nvim")).unwrap();
        let bases = [files];
        assert!(placed(&bases, ".config/nvim/init.lua").unwrap());
        assert!(placed(&bases, ".config/nvim").unwrap());
        assert!(!placed(&bases, ".config/git/config").unwrap());
        let drop_in = dir.path().join("override.conf");
        fs::write(
            &drop_in,
            "[Service]\nExecStart=\nExecStart=/nix/store/abc-home-manager-generation/activate\n",
        )
        .unwrap();
        assert_eq!(
            activation_generations(&drop_in).unwrap(),
            [std::path::Path::new(
                "/nix/store/abc-home-manager-generation/home-files"
            )]
        );
    }

    #[test]
    fn home_manager_wrappers_and_user_drop_ins_name_generations() {
        let dir = tempfile::tempdir().unwrap();
        let generation = "/nix/store/abc-home-manager-generation";
        // Upstream NixOS module: ExecStart=<hm-setup-env> <generation>.
        let service = dir.path().join("home-manager-alice.service");
        fs::write(
            &service,
            format!("[Service]\nExecStart=/nix/store/def-hm-setup-env {generation}\n"),
        )
        .unwrap();
        assert_eq!(
            activation_generations(&service).unwrap(),
            [Path::new(generation).join("home-files")]
        );
        // A wrapper script on disk that runs `<generation>/activate`.
        let script = dir.path().join("wrapper");
        fs::write(
            &script,
            format!("#!/bin/sh\nexec \"{generation}/activate\"\n"),
        )
        .unwrap();
        let unit = dir.path().join("wrapped.service");
        fs::write(
            &unit,
            format!("[Service]\nExecStart={}\n", script.display()),
        )
        .unwrap();
        assert!(generations_in(&fs::read_to_string(&unit).unwrap()).is_empty());
        // User-service drop-ins linked from the Home Manager files derivation.
        let units = dir.path().join("user");
        fs::create_dir_all(units.join("app.service.d")).unwrap();
        fs::create_dir_all(units.join("plain.service")).unwrap();
        fs::write(
            units.join("app.service.d/override.conf"),
            "# /nix/store/xyz-home-manager-files/.config/systemd/user/app.service.d/override.conf\n",
        )
        .unwrap();
        let found = drop_ins(&units).unwrap();
        assert_eq!(found, [units.join("app.service.d/override.conf")]);
        assert_eq!(
            activation_generations(&found[0]).unwrap(),
            [Path::new("/nix/store/xyz-home-manager-files")]
        );
        assert!(drop_ins(&dir.path().join("absent")).unwrap().is_empty());
    }

    #[test]
    fn symlinked_drop_ins_are_owned_by_their_link_target() {
        let dir = tempfile::tempdir().unwrap();
        let units = dir.path().join("user");
        fs::create_dir_all(units.join("app.service.d")).unwrap();
        let link = units.join("app.service.d/override.conf");
        std::os::unix::fs::symlink(
            "/nix/store/xyz-home-manager-files/.config/systemd/user/app.service.d/override.conf",
            &link,
        )
        .unwrap();
        assert_eq!(drop_ins(&units).unwrap(), std::slice::from_ref(&link));
        assert_eq!(
            activation_generations(&link).unwrap(),
            [Path::new("/nix/store/xyz-home-manager-files")]
        );
    }

    #[test]
    fn xdg_data_home_replaces_the_local_share_directory() {
        let home = Path::new("/home/alice");
        let dirs = user_unit_dirs(home, Some("/data/alice".into()), None);
        assert_eq!(dirs[2], Path::new("/data/alice/systemd/user"));
        assert!(!dirs.contains(&home.join(".local/share/systemd/user")));
        for unset in [None, Some("".into()), Some("relative".into())] {
            assert_eq!(
                user_unit_dirs(home, unset, None)[2],
                home.join(".local/share/systemd/user")
            );
        }
    }

    #[test]
    fn xdg_data_dirs_hold_user_drop_ins() {
        let home = Path::new("/home/alice");
        let dirs = user_unit_dirs(home, None, Some("/run/data:relative:/usr/share".into()));
        assert_eq!(
            dirs,
            [
                home.join(".config/systemd/user"),
                Path::new("/etc/systemd/user").to_owned(),
                home.join(".local/share/systemd/user"),
                Path::new("/run/data/systemd/user").to_owned(),
                Path::new("/usr/share/systemd/user").to_owned(),
            ]
        );
        assert!(
            user_unit_dirs(home, Some("".into()), None)
                .contains(&Path::new("/usr/local/share/systemd/user").to_owned())
        );
        let data = tempfile::tempdir().unwrap();
        let units = data.path().join("systemd/user");
        fs::create_dir_all(units.join("app.service.d")).unwrap();
        fs::write(
            units.join("app.service.d/hm.conf"),
            "[Service]\nExecStart=/nix/store/abc-home-manager-generation/activate\n",
        )
        .unwrap();
        let dirs = user_unit_dirs(home, None, Some(data.path().as_os_str().to_owned()));
        let found = drop_ins(&dirs[3]).unwrap();
        assert_eq!(
            activation_generations(&found[0]).unwrap(),
            [Path::new(
                "/nix/store/abc-home-manager-generation/home-files"
            )]
        );
    }
}
